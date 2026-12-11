//! Port of `src/fast_alloc.cpp` + `include/fast_alloc.h`.
//!
//! The public C-style API: `fast_malloc` / `fast_free` / `fast_free_sized` /
//! `fast_calloc` / `fast_realloc` / `fast_aligned_alloc`, statistics, purge,
//! audit and log-level entry points.
//!
//! Zero-size semantics, OOM behaviour, alignment guarantees and the
//! invalid-pointer rejection policy are identical to the C++ original (see
//! the crate root documentation).

#![allow(dead_code)]

use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, Ordering};

#[allow(unused_imports)] // several names are used only under `debug-mode`
use crate::config::{
    class_index_to_size, debug_pat, is_plausible_heap_ptr, is_plausible_user_ptr,
    max_small_request, note_heap_mapping, request_to_class, usable_size, LargeAllocHeader,
    ALIGNMENT, K_HIGHEST_USER_OBJECT_ADDRESS, K_LARGE_LIVE_MAGIC, K_LOWEST_MAPPED_ADDRESS,
    MAX_ALIGNMENT, NUM_SIZE_CLASSES, USER_OFFSET,
};
#[allow(unused_imports)] // Violation / ViolationInfo are used only under `debug-mode`
use crate::debug_aid::{stats, LogLevel, Violation, ViolationInfo};
use crate::global_heap::instance;
use crate::os_memory;
#[allow(unused_imports)] // block_slab_problem / names_no_slab are used only under `debug-mode`
use crate::slab::{block_slab_problem, names_no_slab, FreeBlock};
use crate::tls_cache::{audit_current_thread_cache, tls, TlsCache};

// Sentinel stored in the 'slab' slot of over-aligned blocks:
//   [aligned-32 .. aligned) stash layout:
//     aligned-32: alignment
//     aligned-24: raw (original fast_malloc user pointer)
//     aligned-16: ALIGN_MAGIC   <- read by fast_free as block->slab
//     aligned- 8: requested size
// ALIGN_MAGIC is odd, so it is never a real Slab*.
const ALIGN_MAGIC: usize = 0xA1A2A3A4A5A6A701;

// ===========================================================================
// errno (POSIX asks of malloc that a failed allocation reports ENOMEM)
// ===========================================================================
pub(crate) fn set_errno(v: i32) {
    #[cfg(unix)]
    unsafe {
        *libc::__errno_location() = v;
    }
    #[cfg(windows)]
    unsafe {
        extern "system" {
            fn _set_errno(value: i32);
        }
        _set_errno(v);
    }
}

#[cfg(target_os = "linux")]
mod linux_mremap {
    use core::ffi::c_void;
    extern "C" {
        pub fn mremap(
            addr: *mut c_void,
            old_size: usize,
            new_size: usize,
            flags: i32,
            ...
        ) -> *mut c_void;
    }
    pub const MREMAP_MAYMOVE: i32 = 1;
    pub fn map_failed() -> *mut c_void {
        usize::MAX as *mut c_void
    }
}

// The mremap fast paths (below) recycle address ranges through the kernel:
// one thread's free returns a span to the OS while another thread's
// mremap(MREMAP_MAYMOVE) may land on the very same virtual addresses. That
// ownership transfer is invisible to ThreadSanitizer (it intercepts
// mmap/munmap, not mremap), so the shadow of the old owner's header read
// conflicts with the new owner's header write and TSan reports a data race
// on memory that no two threads actually share. The copy path is
// semantically identical, so the sanitizer CI job (which sets
// FASTALLOC_UNDER_TSAN=1, like the two tests that cap their work under TSan)
// takes it instead.
#[cfg(target_os = "linux")]
fn mremap_fast_paths_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("FASTALLOC_UNDER_TSAN").is_none())
}

#[inline]
fn effective_page_size() -> usize {
    // Queries the system page size at runtime for page-aligned allocation
    // sizing.
    os_memory::page_size()
}

// ---------------------------------------------------------------------------
// One-shot release reports
// ---------------------------------------------------------------------------
fn report_once(flag: &AtomicBool) -> bool {
    !flag.swap(true, Ordering::Relaxed)
}

// One-shot report for a release-build free or realloc whose header does not
// describe a live small block.
#[cfg(not(feature = "debug-mode"))]
fn report_not_a_live_small_block(
    where_: &str,
    ptr: *mut c_void,
    reason: &str,
    slab_field: *mut c_void,
    class_index: u32,
) {
    use std::io::Write;
    static REPORTED: AtomicBool = AtomicBool::new(false);
    if report_once(&REPORTED) {
        let _ = writeln!(
            std::io::stderr(),
            "[fastalloc-invariant] {} of {:p} rejected: {} (slab={:#x}, class_index={}). The \
             pointer is left alone, allocator state is untouched.",
            where_,
            ptr,
            reason,
            slab_field as usize,
            class_index
        );
    }
}

// Checks that a large allocation header has a plausible page-aligned span size.
#[inline]
fn large_header_size_plausible(alloc_size: usize) -> bool {
    let page = effective_page_size();
    alloc_size >= page && alloc_size % page == 0 && alloc_size < (1usize << 48)
}

// Logs diagnostic information once when a large allocation header has an
// invalid size.
fn report_corrupt_large_header(ptr: *mut c_void, alloc_size: usize) {
    use std::io::Write;
    static REPORTED: AtomicBool = AtomicBool::new(false);
    if report_once(&REPORTED) {
        let _ = writeln!(
            std::io::stderr(),
            "[fastalloc-invariant] corrupt large header at {:p}: alloc_size={:#x} (not a \
             page-rounded span). Pointer dropped (leaked), large cache NOT poisoned.",
            ptr,
            alloc_size
        );
    }
}

// Logs diagnostic information once when the stash in front of an
// over-aligned block fails validation.
fn report_corrupt_aligned_stash(ptr: *mut c_void, field: &str, value: usize) {
    use std::io::Write;
    static REPORTED: AtomicBool = AtomicBool::new(false);
    if report_once(&REPORTED) {
        let _ = writeln!(
            std::io::stderr(),
            "[fastalloc-invariant] over-aligned block at {:p}: stash field '{}' = {:#x} is \
             inconsistent with the block. Pointer dropped (leaked), allocator state \
             protected.",
            ptr,
            field,
            value
        );
    }
}

// Logs diagnostic information once when the free or realloc of a pointer
// outside the allocator's memory is dropped.
fn report_outside_allocator_memory(ptr: *mut c_void) {
    use std::io::Write;
    static REPORTED: AtomicBool = AtomicBool::new(false);
    if report_once(&REPORTED) {
        let _ = writeln!(
            std::io::stderr(),
            "[fastalloc-invariant] free of non-plausible pointer {:p} (outside the address \
             range of the allocator's memory, or not 16-byte aligned; never a FastAlloc \
             block). Pointer dropped, allocator state protected.",
            ptr
        );
    }
}

// Logs diagnostic information once if an allocation exit check detects an
// invalid pointer.
fn report_wild_return_value(ptr: *mut c_void) {
    use std::io::Write;
    static REPORTED: AtomicBool = AtomicBool::new(false);
    if report_once(&REPORTED) {
        let _ = writeln!(
            std::io::stderr(),
            "[fastalloc-invariant] refusing to return non-plausible pointer {:p} from \
             fast_malloc (leaked, null returned instead).",
            ptr
        );
    }
}

// POSIX asks of malloc that a failed allocation reports ENOMEM. A request
// that cannot be represented is refused the same way: no block exists for it
// either. A successful allocation leaves errno alone.
#[inline]
fn report_allocation_failure() -> *mut c_void {
    set_errno(libc::ENOMEM);
    core::ptr::null_mut()
}

// Overflow-safe page rounding for request sizing. Returns None when
// 'n + header + page slack' cannot be represented; callers must then fail
// the request (null) instead of wrapping to an invalid span.
#[inline]
fn page_round_up_checked(n: usize, header: usize) -> Option<usize> {
    let page = effective_page_size();
    // Page sizes are powers of two, so 'page - 1' never overflows.
    if n > usize::MAX - header - (page - 1) {
        return None;
    }
    // The slack is added as one precomputed term: 'n + header + page - 1'
    // evaluated left-to-right overflows its intermediate sum at the guard
    // boundary (the C++ wraps there by definition — its "wrap point two" —
    // and the wrapped result equals this associating one).
    Some((n + (header + page - 1)) & !(page - 1))
}

// ===========================================================================
// Debug validation shared by the allocation entry points
// ===========================================================================
#[cfg(feature = "debug-mode")]
mod debug_hooks {
    use super::*;

    pub fn fatal_debug(kind: Violation, ptr: *mut c_void, size: usize, where_: &str) -> ! {
        let mut info = ViolationInfo::new(kind);
        info.ptr = ptr;
        info.size = size;
        info.where_ = String::from(where_);
        crate::debug_aid::report_violation(info);
    }

    // Verify the "freed poison / fresh fill" head+tail windows of a reused
    // block.
    pub unsafe fn check_reuse_pattern(user: *mut u8, usable: usize) {
        const K_SAMPLE: usize = 256;
        let p = user;
        let head = usable.min(K_SAMPLE);
        // Blocks straight out of the slab free list had their first 8 bytes
        // clobbered by list links, so start at +8.
        for i in 8..head {
            if *p.add(i) != debug_pat::POISON_FREE && *p.add(i) != debug_pat::FRESH {
                fatal_debug(
                    Violation::PoisonDisturbed,
                    p.add(i).cast(),
                    usable,
                    "use-after-free write detected on allocation",
                );
            }
        }
        if usable > 2 * K_SAMPLE {
            for i in usable - K_SAMPLE..usable {
                if *p.add(i) != debug_pat::POISON_FREE && *p.add(i) != debug_pat::FRESH {
                    fatal_debug(
                        Violation::PoisonDisturbed,
                        p.add(i).cast(),
                        usable,
                        "use-after-free write detected on allocation",
                    );
                }
            }
        }
    }

    pub unsafe fn registry_insert_or_fail(
        user: *mut c_void,
        size: usize,
        usable: usize,
        large: bool,
        klass: u32,
        where_: &str,
    ) {
        let mut rec = crate::debug_aid::AllocRecord::default();
        rec.ptr = user;
        rec.size = size;
        rec.usable = usable;
        rec.thread_id = crate::debug_aid::current_thread_id();
        rec.class_or_large = if large { 0xFFFFFFFFu32 } else { klass };
        let mut existing = None;
        if !crate::debug_aid::registry().insert(rec, &mut existing) {
            let mut info = ViolationInfo::new(Violation::DoubleFree);
            info.ptr = user;
            info.size = size;
            info.where_ = String::from(where_);
            if let Some(e) = existing {
                info.record = e;
                info.has_record = true;
            }
            crate::debug_aid::report_violation(info);
        }
    }

    // Common debug bookkeeping for a block handed to the user.
    pub unsafe fn debug_on_alloc_small(user: *mut c_void, size: usize, class_index: usize) {
        let block = (user as *mut u8).sub(USER_OFFSET) as *mut FreeBlock;
        let block_size = class_index_to_size(class_index);
        let usable = usable_size(class_index);
        check_reuse_pattern(user.cast(), usable);
        crate::debug_aid::debug_check::write_front_canary(core::ptr::addr_of_mut!((*block).canary));
        // Red zone spans from end-of-request to end-of-BLOCK (includes the
        // RED_ZONE_RESERVE tail), so it is never empty.
        crate::debug_aid::debug_check::fill_rear_red_zone(
            (user as *mut u8).add(size),
            block_size - USER_OFFSET - size,
        );
        registry_insert_or_fail(
            user,
            size,
            usable,
            false,
            class_index as u32,
            "fast_malloc: allocation of an already-live pointer",
        );
    }

    pub unsafe fn debug_on_alloc_large(user: *mut c_void, size: usize, alloc_size: usize) {
        let usable = alloc_size - core::mem::size_of::<LargeAllocHeader>();
        // UAF check: the sample windows must be all-zero (fresh mmap), all
        // POISON_FREE (cached after a free) or all FRESH (prior debug fill).
        {
            const K_SAMPLE: usize = 256;
            let p = user as *const u8;
            let head = usable.min(K_SAMPLE);
            let ok_byte = |b: u8| b == debug_pat::POISON_FREE || b == debug_pat::FRESH || b == 0;
            for i in 0..head {
                if !ok_byte(*p.add(i)) {
                    fatal_debug(
                        Violation::PoisonDisturbed,
                        p.add(i) as *mut c_void,
                        usable,
                        "use-after-free write detected on large allocation",
                    );
                }
            }
            if usable > 2 * K_SAMPLE {
                for i in usable - K_SAMPLE..usable {
                    if !ok_byte(*p.add(i)) {
                        fatal_debug(
                            Violation::PoisonDisturbed,
                            p.add(i) as *mut c_void,
                            usable,
                            "use-after-free write detected on large allocation",
                        );
                    }
                }
            }
        }
        crate::debug_aid::debug_check::fill_rear_red_zone(
            (user as *mut u8).add(size),
            usable - size,
        );
        registry_insert_or_fail(
            user,
            size,
            usable,
            true,
            0,
            "fast_malloc(large): allocation of an already-live pointer",
        );
    }

    // Common debug validation when the user returns a block.
    pub unsafe fn debug_on_free_small(
        user: *mut c_void,
        block: *mut FreeBlock,
    ) -> crate::debug_aid::AllocRecord {
        let mut rec = None;
        if !crate::debug_aid::registry().erase(user, &mut rec) {
            // Not a live allocation. Classify exactly: a pointer inside a
            // span the allocator still holds is a double free (the freed
            // block sits in a slab); a pointer into the program's own
            // memory - a thread stack, a static, or garbage that landed
            // inside the address envelope because reservations and the
            // program's mappings interleave - was never a FastAlloc block
            // and is an invalid free. The envelope check alone cannot tell
            // these apart, so the span structures decide.
            let kind = if crate::os_memory::owns_memory(user) {
                Violation::DoubleFree
            } else {
                Violation::InvalidFree
            };
            fatal_debug(
                kind,
                user,
                0,
                "fast_free: pointer is not live (double free or invalid free)",
            );
        }
        let rec = rec.unwrap();
        // The slab the header names has to own the block.
        if let Some(problem) = block_slab_problem(block, crate::slab::NUM_ARENAS as u32) {
            fatal_debug(
                if names_no_slab(block) {
                    Violation::BadSlabMagic
                } else {
                    Violation::BadBlockHeader
                },
                user,
                0,
                problem,
            );
        }
        if !crate::debug_aid::debug_check::front_canary_ok(core::ptr::addr_of!((*block).canary)) {
            fatal_debug(
                Violation::FrontCanaryBroken,
                user,
                rec.size,
                "fast_free: front canary destroyed (buffer underflow)",
            );
        }
        let block_size = class_index_to_size((*block).class_index as usize);
        if !crate::debug_aid::debug_check::rear_red_zone_ok(
            (user as *mut u8).add(rec.size),
            block_size - USER_OFFSET - rec.size,
        ) {
            fatal_debug(
                Violation::RearCanaryBroken,
                user,
                rec.size,
                "fast_free: rear red zone destroyed (buffer overflow)",
            );
        }
        crate::debug_aid::debug_check::poison_freed(
            user.cast(),
            usable_size((*block).class_index as usize),
        );
        rec
    }

    pub unsafe fn debug_on_free_large(
        user: *mut c_void,
        header: *mut LargeAllocHeader,
    ) -> crate::debug_aid::AllocRecord {
        let mut rec = None;
        if !crate::debug_aid::registry().erase(user, &mut rec) {
            // Same exact classification as the small path: span-owned (or
            // a header whose liveness marker still stands - a cached span
            // whose record was already erased) is a double free; anything
            // else was never a FastAlloc block. The slab slot was already
            // read to route here, so re-reading it through the header adds
            // no new dereference.
            let owned = crate::os_memory::owns_memory(user)
                || (*header).slab as usize == debug_pat::LARGE_MAGIC as usize;
            let kind = if owned {
                Violation::DoubleFree
            } else {
                Violation::InvalidFree
            };
            fatal_debug(
                kind,
                user,
                0,
                "fast_free: pointer is not live (double free or invalid free)",
            );
        }
        let mut rec = rec.unwrap();
        if (*header).slab as usize != debug_pat::LARGE_MAGIC as usize {
            fatal_debug(
                Violation::BadLargeMagic,
                user,
                0,
                "fast_free: large header magic destroyed (buffer underflow)",
            );
        }
        // alloc_size must be page-aligned and match the recorded span exactly;
        // any other value means the header (ptr-8..ptr-1) was overwritten.
        {
            let page = os_memory::page_size();
            if rec.usable != 0
                && (*header).alloc_size != rec.usable + core::mem::size_of::<LargeAllocHeader>()
            {
                fatal_debug(
                    Violation::BadLargeMagic,
                    user,
                    rec.size,
                    "fast_free: large header size field corrupted (buffer underflow)",
                );
            }
            if (*header).alloc_size < core::mem::size_of::<LargeAllocHeader>() + 1
                || (*header).alloc_size % page != 0
            {
                fatal_debug(
                    Violation::BadLargeMagic,
                    user,
                    (*header).alloc_size,
                    "fast_free: large header size field corrupted (buffer underflow)",
                );
            }
        }
        let mut usable = rec.usable;
        if usable == 0 {
            usable = (*header).alloc_size - core::mem::size_of::<LargeAllocHeader>();
        }
        if !crate::debug_aid::debug_check::rear_red_zone_ok(
            (user as *mut u8).add(rec.size),
            usable - rec.size,
        ) {
            fatal_debug(
                Violation::RearCanaryBroken,
                user,
                rec.size,
                "fast_free: rear red zone destroyed (buffer overflow)",
            );
        }
        crate::debug_aid::debug_check::poison_freed(user.cast(), usable);
        rec.usable = usable;
        rec
    }
}

#[cfg(feature = "debug-mode")]
use debug_hooks::{
    debug_on_alloc_large, debug_on_alloc_small, debug_on_free_large, debug_on_free_small,
    fatal_debug,
};

// Updates debug registry and red-zone tracking when a large span is shrunk
// in place.
#[cfg(feature = "debug-mode")]
unsafe fn debug_update_kept_large_span(ptr: *mut c_void, new_size: usize, span_usable: usize) {
    if span_usable < new_size {
        return; // defensive; caller guarantees
    }
    let mut rec = None;
    if crate::debug_aid::registry().erase(ptr, &mut rec) {
        let mut r = rec.unwrap();
        r.size = new_size; // logical size changed; span (usable) did not
        let mut existing = None;
        crate::debug_aid::registry().insert(r, &mut existing);
    }
    crate::debug_aid::debug_check::fill_rear_red_zone(
        (ptr as *mut u8).add(new_size),
        span_usable - new_size,
    );
}

// Entry guard of the free and realloc paths for a pointer that cannot be a
// user pointer (is_plausible_user_ptr). Such a pointer was never a block, so
// nothing is read through it. Debug builds do not let every one of them pass
// unnoticed: an aligned address in the range where the program's own objects
// live is a stack or static object, an address at the edge of the allocator's
// memory, or garbage among them, and is reported like any other foreign
// pointer. The null page, misaligned values and addresses beyond that range
// are dropped in every build.
#[inline]
#[allow(unreachable_code)] // debug-mode FatalDebug is [[noreturn]]
fn reject_outside_allocator_memory(where_: &str, ptr: *mut c_void) -> bool {
    if is_plausible_user_ptr(ptr) {
        return false;
    }
    #[cfg(feature = "debug-mode")]
    {
        let v = ptr as usize;
        if (K_LOWEST_MAPPED_ADDRESS..K_HIGHEST_USER_OBJECT_ADDRESS).contains(&v) && (v & 0xF) == 0 {
            let site = format!(
                "{}: {:p} is outside the memory this allocator handed out (a stack or \
                 static object of the program, an address at the edge of its memory, or \
                 garbage); it was never a FastAlloc block",
                where_, ptr
            );
            fatal_debug(Violation::InvalidFree, ptr, 0, &site);
        }
    }
    #[cfg(not(feature = "debug-mode"))]
    {
        let _ = where_;
    }
    report_outside_allocator_memory(ptr);
    true
}

// ===========================================================================
// Core allocation entry points
// ===========================================================================

/// Allocates size bytes of memory from a thread-local cache.
///
/// # Safety
/// The returned pointer must be freed with [`fast_free`] (or
/// [`fast_free_sized`]). Behaves like the C `fast_malloc` (see crate docs).
// #[allow(unreachable_code)]: the debug-mode FatalDebug calls are
// [[noreturn]]; the release-path statements after them exist for the other
// build, exactly as in the C++.
#[allow(unreachable_code)]
pub unsafe fn fast_malloc(size: usize) -> *mut c_void {
    // Zero-size policy: unique non-null pointer.
    let mut size = size;
    if size == 0 {
        size = 1;
    }

    if size > max_small_request() {
        // The C++ adds the header with defined unsigned wrap and detects the
        // wrap on the next line; Rust dev builds panic on the overflow, so
        // the wrap is explicit here.
        let mut alloc_size = size.wrapping_add(core::mem::size_of::<LargeAllocHeader>());
        if alloc_size < size {
            return report_allocation_failure();
        }

        let page_size = effective_page_size();
        if alloc_size > usize::MAX - page_size + 1 {
            return report_allocation_failure();
        }
        // Same associating as page_round_up_checked: the left-to-right sum
        // would overflow its intermediate at the guard boundary (C++ wraps
        // there by definition and yields this same rounded value).
        alloc_size = (alloc_size + (page_size - 1)) & !(page_size - 1);

        // AllocateLargeCached handles both TLS bins and GlobalHeap fallbacks.
        let cache = tls();
        let cached_mem = TlsCache::allocate_large_cached(cache, alloc_size);
        if !cached_mem.is_null() {
            // Exit gate: the memory comes from os_memory::allocate_pages or a
            // moving mremap, both of which record its address range.
            if !is_plausible_user_ptr(cached_mem.cast()) {
                #[cfg(feature = "debug-mode")]
                {
                    fatal_debug(
                        Violation::InternalInvariant,
                        cached_mem.cast(),
                        0,
                        "fast_malloc: a large block lies outside the recorded range of the \
                         allocator's memory",
                    );
                }
                report_wild_return_value(cached_mem.cast());
                return report_allocation_failure();
            }
            // Count the span's usable bytes so alloc and free statistics
            // balance. The header sits 16 bytes in front of the user pointer
            // that allocate_large_cached returned.
            let h = cached_mem.cast::<LargeAllocHeader>().sub(1); // -sizeof(LargeAllocHeader)
            #[cfg(feature = "debug-mode")]
            {
                // The cache may serve a LARGER span than requested (class
                // fit); poison/red-zone math must use the span's real size,
                // read from the header allocate_large_cached just wrote.
                debug_on_alloc_large(cached_mem.cast(), size, (*h).alloc_size);
            }
            TlsCache::count_large_alloc(
                cache,
                (*h).alloc_size - core::mem::size_of::<LargeAllocHeader>(),
            );
            #[cfg(feature = "logging")]
            if crate::debug_aid::log_enabled(LogLevel::Trace) {
                crate::debug_aid::log_event(
                    LogLevel::Trace,
                    "alloc-large",
                    format!("ptr={:p} size={} span={}", cached_mem, size, alloc_size),
                );
            }
            return cached_mem.cast();
        }
        return report_allocation_failure();
    }

    let class_index = request_to_class(size);
    let cache = tls();
    let block = TlsCache::allocate_block(cache, class_index);
    if block.is_null() {
        return report_allocation_failure();
    }

    let user = (block as *mut u8).add(USER_OFFSET);
    // Exit gate: every slab lies in memory obtained through
    // os_memory::allocate_pages, which records its address range.
    if !is_plausible_user_ptr(user.cast()) {
        #[cfg(feature = "debug-mode")]
        {
            fatal_debug(
                Violation::InternalInvariant,
                user.cast(),
                0,
                "fast_malloc: a small block lies outside the recorded range of the \
                 allocator's memory",
            );
        }
        report_wild_return_value(user.cast());
        return report_allocation_failure();
    }
    #[cfg(feature = "debug-mode")]
    {
        debug_on_alloc_small(user.cast(), size, class_index);
        // Exact requested bytes: the debug registry's free path counts rec.size.
        TlsCache::count_small_alloc(cache, size);
    }
    #[cfg(not(feature = "debug-mode"))]
    {
        // Usable bytes: tracked so alloc and free statistics balance.
        TlsCache::count_small_alloc(cache, usable_size(class_index));
    }
    #[cfg(feature = "logging")]
    if crate::debug_aid::log_enabled(LogLevel::Trace) {
        crate::debug_aid::log_event(
            LogLevel::Trace,
            "alloc-small",
            format!("ptr={:p} size={} class={}", user, size, class_index),
        );
    }
    user.cast()
}

/// Deallocates a block obtained from fast_malloc, fast_calloc, fast_realloc
/// or fast_aligned_alloc.
///
/// # Safety
/// `ptr` must be null or a pointer returned by this allocator's allocation
/// functions (foreign pointers are dropped safely with a report).
pub unsafe fn fast_free(ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }

    // A pointer outside the allocator's memory was never a block: dropped
    // before its header is read.
    if reject_outside_allocator_memory("fast_free", ptr) {
        return;
    }

    let block = (ptr as *mut u8).sub(USER_OFFSET) as *mut FreeBlock;
    let slab_field = (*block).slab;

    // A large block is live only while its header carries the liveness
    // marker. Once the span has been returned that slot holds the link of
    // whichever list the span is parked on (null, or a 16-aligned entry
    // address), so a returned span never reads as live from here on.
    if slab_field as usize == K_LARGE_LIVE_MAGIC {
        let header =
            (ptr as *mut u8).sub(core::mem::size_of::<LargeAllocHeader>()) as *mut LargeAllocHeader;
        // The debug path re-reads the header after validating it (C++ shape).
        #[allow(unused_mut, unused_assignments)]
        let mut alloc_size = (*header).alloc_size;
        #[cfg(feature = "debug-mode")]
        {
            debug_on_free_large(ptr, header);
            alloc_size = (*header).alloc_size; // header validated; size trustworthy
        }
        #[cfg(not(feature = "debug-mode"))]
        {
            // Validate large header span size before caching or returning.
            if !large_header_size_plausible(alloc_size) {
                report_corrupt_large_header(ptr, alloc_size);
                return;
            }
        }
        TlsCache::count_large_free(tls(), alloc_size - core::mem::size_of::<LargeAllocHeader>());
        #[cfg(feature = "logging")]
        if crate::debug_aid::log_enabled(LogLevel::Trace) {
            crate::debug_aid::log_event(
                LogLevel::Trace,
                "free-large",
                format!("ptr={:p} span={}", ptr, alloc_size),
            );
        }
        // Return to large allocation cache (TLS -> GlobalHeap).
        TlsCache::deallocate_large_cached(tls(), header.cast::<u8>(), alloc_size);
        return;
    }

    if slab_field as usize == ALIGN_MAGIC {
        // Over-aligned block: recover the raw pointer from the stash and
        // recurse. The stash also lets realloc recover the original size.
        // The stash is user-writable, so revalidate before recursing:
        // alignment must be a supported power of two and raw must
        // round-trip (round_up(raw + 32, alignment) == ptr). Without the
        // round-trip, a forged raw converts an adjacent-buffer overflow
        // into a constrained invalid-free primitive.
        let alignment = *((ptr as *mut u8).sub(32) as *const usize);
        let raw = *((ptr as *mut u8).sub(24) as *const *mut c_void);
        let mut bad_field = "alignment";
        let mut stash_ok =
            (ALIGNMENT..=MAX_ALIGNMENT).contains(&alignment) && (alignment & (alignment - 1)) == 0;
        if stash_ok {
            bad_field = "raw";
            let expect = ((raw as usize + 32 + alignment - 1) & !(alignment - 1)) as *mut c_void;
            stash_ok = expect == ptr;
        }
        if !stash_ok {
            report_corrupt_aligned_stash(
                ptr,
                bad_field,
                if bad_field.starts_with('a') {
                    alignment
                } else {
                    raw as usize
                },
            );
            return; // drop (leak) rather than free a forged raw
        }
        #[cfg(feature = "debug-mode")]
        {
            // The registry tracks the ALIGNED pointer; rebuild the raw
            // pointer's record so fast_free(raw) validates normally.
            let mut rec = None;
            if crate::debug_aid::registry().erase(ptr, &mut rec) {
                let mut r = rec.unwrap();
                r.ptr = raw;
                r.size = r.size + alignment + 32;
                let mut existing = None;
                crate::debug_aid::registry().insert(r, &mut existing);
            }
        }
        fast_free(raw);
        return;
    }

    // Small block. Its header names a slab and a size class; a header that
    // names neither belongs to a span that was already returned, or to
    // memory the allocator never issued.
    #[cfg(feature = "debug-mode")]
    {
        let rec = debug_on_free_small(ptr, block);
        if TlsCache::deallocate_block(tls(), rec.class_or_large as usize, block) {
            TlsCache::count_small_free(tls(), rec.size);
        }
    }
    #[cfg(not(feature = "debug-mode"))]
    {
        // Weak plausibility only: the header names a slab-shaped address of
        // a known class. The full slab-ownership validation (slab magic,
        // block range) happens where the block reaches a slab - the batch
        // flush of the thread cache (block_slab_usable) - which is also
        // where a block whose header was corrupted after the fact is
        // dropped; here the free is still accounted for, because the block
        // was handed out and is being returned (the differential tests
        // pin this: the accounting of a dropped corrupted block stays
        // balanced). Nothing that fails the full validation can reach a
        // slab free list, and the canary state check in
        // deallocate_block rejects a block that is not live.
        if !is_plausible_heap_ptr(slab_field.cast())
            || ((*block).class_index as usize) >= NUM_SIZE_CLASSES
        {
            report_not_a_live_small_block(
                "fast_free",
                ptr,
                if is_plausible_heap_ptr(slab_field.cast()) {
                    "class_index is out of range"
                } else {
                    "the header names no slab"
                },
                slab_field.cast(),
                (*block).class_index,
            );
            return;
        }
        // The free is accounted for only if the cache takes the block.
        let freed_bytes = usable_size((*block).class_index as usize);
        let cache = tls();
        if TlsCache::deallocate_block(cache, (*block).class_index as usize, block) {
            TlsCache::count_small_free(cache, freed_bytes);
        }
    }
    #[cfg(feature = "logging")]
    if crate::debug_aid::log_enabled(LogLevel::Trace) {
        crate::debug_aid::log_event(LogLevel::Trace, "free-small", format!("ptr={:p}", ptr));
    }
}

/// Deallocates a block, giving the size it was allocated with.
///
/// # Safety
/// `ptr` must be null or a pointer returned by this allocator. A hint that
/// does not match the block is ignored and the block is freed by its header.
pub unsafe fn fast_free_sized(ptr: *mut c_void, size: usize) {
    if ptr.is_null() {
        return;
    }

    // A pointer outside the allocator's memory was never a block: dropped
    // before its header is read.
    if reject_outside_allocator_memory("fast_free_sized", ptr) {
        return;
    }

    if size > max_small_request() {
        fast_free(ptr); // large or aligned: full path
        return;
    }

    let block = (ptr as *mut u8).sub(USER_OFFSET) as *mut FreeBlock;

    // If the header shows this is not a plain small block (a large span, an
    // over-aligned block, a span that was already returned, memory the
    // allocator never issued, or a mismatched size hint), fall back to the
    // fully general path, which decides what to do with it.
    let slab_field = (*block).slab;
    if slab_field as usize == K_LARGE_LIVE_MAGIC
        || slab_field as usize == ALIGN_MAGIC
        || !is_plausible_heap_ptr(slab_field.cast())
    {
        fast_free(ptr);
        return;
    }
    #[cfg(feature = "debug-mode")]
    {
        // Registry is the source of truth for the class; also cross-checks
        // the hint.
        fast_free(ptr);
    }

    #[cfg(not(feature = "debug-mode"))]
    {
        // Release fast path. The hint selects the size class of the bin to
        // use; the header's class_index is still read and must agree with
        // it, or the block goes through the general path.
        let class_index = request_to_class(size);
        if ((*block).class_index as usize) != class_index {
            fast_free(ptr);
            return;
        }
        // Maintain deallocation statistics, and only for a free the cache
        // takes.
        let freed_bytes = usable_size(class_index);
        let cache = tls();
        if TlsCache::deallocate_block(cache, class_index, block) {
            TlsCache::count_small_free(cache, freed_bytes);
        }
    }
}

/// Allocates and zero-initializes memory.
///
/// # Safety
/// The returned pointer must be freed with [`fast_free`].
pub unsafe fn fast_calloc(num: usize, size: usize) -> *mut c_void {
    if num != 0 && size > usize::MAX / num {
        return report_allocation_failure();
    }
    let total = num * size;
    let ptr = fast_malloc(total);
    if !ptr.is_null() && total > 0 {
        core::ptr::write_bytes(ptr.cast::<u8>(), 0, total);
    }
    ptr
}

/// Reallocates memory to a new size, copying existing contents if necessary.
///
/// # Safety
/// `ptr` must be null or a live block from this allocator.
pub unsafe fn fast_realloc(ptr: *mut c_void, new_size: usize) -> *mut c_void {
    TlsCache::count_realloc(tls());

    // C11 semantics: realloc(p, 0) == free(p), returns null.
    if new_size == 0 {
        fast_free(ptr);
        return core::ptr::null_mut();
    }
    if ptr.is_null() {
        return fast_malloc(new_size);
    }

    // A pointer outside the allocator's memory was never a block: rejected
    // before its header is read.
    if reject_outside_allocator_memory("fast_realloc", ptr) {
        set_errno(libc::EINVAL);
        return core::ptr::null_mut();
    }

    #[cfg(feature = "debug-mode")]
    {
        // realloc resizes only a block its caller still owns. A pointer that
        // is not in the registry was already returned, or was never issued,
        // and is rejected exactly like a second free. The record is put
        // straight back: the paths below update it and the final free erases
        // it.
        let mut live = None;
        if !crate::debug_aid::registry().erase(ptr, &mut live) {
            // Exact classification, as in debug_on_free_small: span-owned
            // memory is a double free / use after free; the program's own
            // memory (a stack or static object that slipped past the
            // address-envelope check) was never a FastAlloc block.
            let kind = if crate::os_memory::owns_memory(ptr) {
                Violation::DoubleFree
            } else {
                Violation::InvalidFree
            };
            fatal_debug(
                kind,
                ptr,
                0,
                "fast_realloc: pointer is not live (double free or use after free)",
            );
        }
        let mut existing = None;
        crate::debug_aid::registry().insert(live.unwrap(), &mut existing);
    }

    let block = (ptr as *mut u8).sub(USER_OFFSET) as *mut FreeBlock;
    let slab_field = (*block).slab;

    // ---- Over-aligned blocks ---------------------------------------------
    if slab_field as usize == ALIGN_MAGIC {
        // Stash (written by fast_aligned_alloc): [alignment][raw][MAGIC][size]
        // at ptr-32/-24/-16/-8. The stash lives in user-writable memory, so
        // every field is revalidated before use (see fast_alloc.cpp for the
        // full list of what each check prevents).
        let alignment = *((ptr as *mut u8).sub(32) as *const usize);
        let raw = *((ptr as *mut u8).sub(24) as *const *mut c_void);
        let old_size = *((ptr as *mut u8).sub(8) as *const usize);
        let mut bad_field = "alignment";
        let mut stash_ok =
            (ALIGNMENT..=MAX_ALIGNMENT).contains(&alignment) && (alignment & (alignment - 1)) == 0;
        if stash_ok {
            bad_field = "raw";
            // A round-trip-passing raw always lies inside this allocation's
            // own span, so reading the raw block's header below is safe.
            let expect = ((raw as usize + 32 + alignment - 1) & !(alignment - 1)) as *mut c_void;
            stash_ok = expect == ptr;
        }
        if stash_ok {
            bad_field = "size";
            stash_ok = old_size <= usize::MAX - alignment - 32;
        }
        if stash_ok {
            // Capacity cross-check against the raw block's true size.
            let raw_block = (raw as *mut u8).sub(USER_OFFSET) as *mut FreeBlock;
            let raw_slab = (*raw_block).slab;
            let raw_is_large = raw_slab as usize == K_LARGE_LIVE_MAGIC;
            if raw_is_large {
                let raw_header = (raw as *mut u8).sub(core::mem::size_of::<LargeAllocHeader>())
                    as *mut LargeAllocHeader;
                if !large_header_size_plausible((*raw_header).alloc_size) {
                    bad_field = "raw"; // not a real block start
                    stash_ok = false;
                } else {
                    stash_ok = old_size + 32
                        <= (*raw_header).alloc_size - core::mem::size_of::<LargeAllocHeader>();
                }
            } else if !is_plausible_heap_ptr(raw_slab.cast())
                || ((*raw_block).class_index as usize) >= NUM_SIZE_CLASSES
            {
                bad_field = "raw"; // not a real block start
                stash_ok = false;
            } else {
                #[cfg(not(feature = "debug-mode"))]
                {
                    // The raw block goes back on a free list together with
                    // the aligned pointer, and the record in front of the
                    // aligned pointer outlives that free: liveness is decided
                    // by the raw block's stamp, never by the record.
                    if (*raw_block).canary != crate::slab::block_live_stamp() {
                        report_not_a_live_small_block(
                            "fast_realloc",
                            raw,
                            "the block was already freed",
                            raw_slab.cast(),
                            (*raw_block).class_index,
                        );
                        set_errno(libc::EINVAL);
                        return core::ptr::null_mut();
                    }
                }
                stash_ok = old_size + 32 <= usable_size((*raw_block).class_index as usize);
            }
        }
        if !stash_ok {
            let bad_value = if bad_field.starts_with('a') {
                alignment
            } else if bad_field.starts_with('r') {
                raw as usize
            } else {
                old_size
            };
            report_corrupt_aligned_stash(ptr, bad_field, bad_value);
            set_errno(libc::EINVAL);
            return core::ptr::null_mut();
        }
        if new_size <= old_size {
            // Keep alignment; record the new logical size in the stash so a
            // later grow-copy moves exactly the live bytes.
            *((ptr as *mut u8).sub(8) as *mut usize) = new_size;
            #[cfg(feature = "debug-mode")]
            {
                // The registry record must track the new logical size
                // exactly like the small/large in-place paths do; and the
                // rear red zone must be repainted for the same reason (see
                // the C++ original).
                let mut rec = None;
                if crate::debug_aid::registry().erase(ptr, &mut rec) {
                    let mut r = rec.unwrap();
                    r.size = new_size;
                    let mut existing = None;
                    crate::debug_aid::registry().insert(r, &mut existing);
                    let raw_base = *((ptr as *mut u8).sub(24) as *const *mut c_void);
                    let zone_begin_offset = new_size + alignment + 32;
                    if r.usable > zone_begin_offset {
                        crate::debug_aid::debug_check::fill_rear_red_zone(
                            (raw_base as *mut u8).add(zone_begin_offset),
                            r.usable - zone_begin_offset,
                        );
                    }
                }
            }
            return ptr;
        }
        let new_ptr = fast_aligned_alloc(alignment, new_size);
        // The alignment was validated above, so this is a failure to get
        // memory; realloc reports it itself, not through the inner call.
        if new_ptr.is_null() {
            return report_allocation_failure();
        }
        core::ptr::copy_nonoverlapping(
            ptr.cast::<u8>(),
            new_ptr.cast::<u8>(),
            old_size.min(new_size),
        );
        fast_free(ptr);
        return new_ptr;
    }

    // A large block is live only while its header carries the liveness
    // marker; a returned span carries a list link in the same slot.
    let is_large = slab_field as usize == K_LARGE_LIVE_MAGIC;

    #[allow(unused_assignments)] // mirrors the C++ init shape
    let mut old_size = 0usize;
    if is_large {
        let header =
            (ptr as *mut u8).sub(core::mem::size_of::<LargeAllocHeader>()) as *mut LargeAllocHeader;
        // Validate header alloc_size before sizing shrink or grow operations.
        if !large_header_size_plausible((*header).alloc_size) {
            report_corrupt_large_header(ptr, (*header).alloc_size);
            set_errno(libc::EINVAL);
            return core::ptr::null_mut();
        }
        old_size = (*header).alloc_size - core::mem::size_of::<LargeAllocHeader>();
    } else {
        // fast_free validates class_index before indexing the size tables;
        // this path must too, or a corrupted header makes usable_size read
        // past the table and use garbage as the shrink/copy bound. Same
        // guard, same contract: reject, never read.
        if ((*block).class_index as usize) >= NUM_SIZE_CLASSES {
            #[cfg(feature = "debug-mode")]
            {
                let mut info = ViolationInfo::new(Violation::InternalInvariant);
                info.ptr = ptr;
                info.where_ = String::from(
                    "fast_realloc: block header class_index out of range (corrupt header)",
                );
                crate::debug_aid::report_violation(info);
            }
            #[cfg(not(feature = "debug-mode"))]
            {
                report_not_a_live_small_block(
                    "fast_realloc",
                    ptr,
                    "class_index is out of range",
                    slab_field.cast(),
                    (*block).class_index,
                );
                set_errno(libc::EINVAL);
                return core::ptr::null_mut();
            }
        }
        #[cfg(not(feature = "debug-mode"))]
        {
            // The header must also name a slab: a small block always does,
            // while a returned span or foreign memory does not.
            if !is_plausible_heap_ptr(slab_field.cast()) {
                report_not_a_live_small_block(
                    "fast_realloc",
                    ptr,
                    "the header names no slab",
                    slab_field.cast(),
                    (*block).class_index,
                );
                set_errno(libc::EINVAL);
                return core::ptr::null_mut();
            }
            // A block on a free list is not live: returning it stamps the
            // block, handing it out stamps it back. Resizing a returned
            // block would hand a dangling pointer back (shrink) or copy out
            // of memory the allocator holds (grow), so it is rejected like
            // any other non-live pointer.
            if (*block).canary != crate::slab::block_live_stamp() {
                report_not_a_live_small_block(
                    "fast_realloc",
                    ptr,
                    "the block was already freed",
                    slab_field.cast(),
                    (*block).class_index,
                );
                set_errno(libc::EINVAL);
                return core::ptr::null_mut();
            }
        }
        old_size = usable_size((*block).class_index as usize);
    }

    if new_size <= old_size {
        let mut should_shrink = false;
        if !is_large {
            let new_class_index = request_to_class(new_size);
            if ((*block).class_index as usize) > new_class_index + 1 {
                should_shrink = true;
            }
        } else {
            let page_size = effective_page_size();
            if old_size - new_size >= page_size {
                should_shrink = true;
            }
        }
        if !should_shrink {
            #[cfg(feature = "debug-mode")]
            {
                // In-place reuse (no move): the logical size changed, so the
                // registry record and the red zone must track the new size.
                let mut rec = None;
                if crate::debug_aid::registry().erase(ptr, &mut rec) {
                    let mut r = rec.unwrap();
                    r.size = new_size;
                    let mut existing = None;
                    crate::debug_aid::registry().insert(r, &mut existing);
                }
                if !is_large {
                    let blk = (ptr as *mut u8).sub(USER_OFFSET) as *mut FreeBlock;
                    let block_size = class_index_to_size((*blk).class_index as usize);
                    crate::debug_aid::debug_check::fill_rear_red_zone(
                        (ptr as *mut u8).add(new_size),
                        block_size - USER_OFFSET - new_size,
                    );
                } else {
                    let h = (ptr as *mut u8).sub(core::mem::size_of::<LargeAllocHeader>())
                        as *mut LargeAllocHeader;
                    let usable = (*h).alloc_size - core::mem::size_of::<LargeAllocHeader>();
                    crate::debug_aid::debug_check::fill_rear_red_zone(
                        (ptr as *mut u8).add(new_size),
                        usable - new_size,
                    );
                }
            }
            return ptr;
        }

        // In-place large shrink: keep the front pages, release the tail back
        // to the OS instead of copy+remap. Pooled spans skip mremap
        // entirely: a shrink would unmap a sub-range of a pool chunk (VMA
        // split) and the pool cannot track that; keeping the span is correct
        // and retention stays bounded by the page-cache caps.
        if is_large {
            let header = (ptr as *mut u8).sub(core::mem::size_of::<LargeAllocHeader>())
                as *mut LargeAllocHeader;
            let Some(needed) =
                page_round_up_checked(new_size, core::mem::size_of::<LargeAllocHeader>())
            else {
                // new_size + header + page slack does not fit in usize.
                // The old block stays valid; realloc must fail.
                set_errno(libc::ENOMEM);
                return core::ptr::null_mut();
            };
            let span_usable = (*header).alloc_size - core::mem::size_of::<LargeAllocHeader>();
            if needed >= (*header).alloc_size {
                debug_keep_span(ptr, new_size, span_usable);
                return ptr; // rounding ate the gain
            }
            let base = header as *mut u8;
            #[allow(unused_assignments)] // the C++ tracks the outcome across cfg arms
            let mut shrunk_in_place = false;
            #[cfg(all(target_os = "linux", not(feature = "winva-emulation")))]
            {
                if os_memory::is_pool_backed(base) || !mremap_fast_paths_enabled() {
                    debug_keep_span(ptr, new_size, span_usable);
                    return ptr; // pooled: keep span
                }
                // mremap shrink: releases the tail pages, never moves the base.
                let released = (*header).alloc_size - needed;
                let shrunk = linux_mremap::mremap(base.cast(), (*header).alloc_size, needed, 0);
                if shrunk != linux_mremap::map_failed() {
                    // shrunk == base for non-MAYMOVE calls.
                    (*header).alloc_size = needed;
                    stats::count_os_free(released);
                    // Keep live-bytes in step with the span (fast_free will
                    // count the SHRUNK span; the original malloc counted the
                    // ORIGINAL span). Byte-only adjustment: n=0 leaves the
                    // block counters untouched.
                    stats::count_large_free(0, released);
                    shrunk_in_place = true;
                } else {
                    debug_keep_span(ptr, new_size, span_usable);
                    return ptr; // keep the old span
                }
            }
            #[cfg(any(windows, feature = "winva-emulation"))]
            {
                let released = (*header).alloc_size - needed;
                os_memory::decommit_pages(base.add(needed), released);
                stats::count_os_free(released);
                (*header).alloc_size = needed;
                // Mirror the Linux mremap-shrink accounting above.
                stats::count_large_free(0, released);
                shrunk_in_place = true;
            }
            #[cfg(not(any(
                windows,
                feature = "winva-emulation",
                all(target_os = "linux", not(feature = "winva-emulation"))
            )))]
            {
                // No in-place shrink primitive on this platform: keep the
                // span.
                let _ = base;
                debug_keep_span(ptr, new_size, span_usable);
                return ptr;
            }
            let _ = shrunk_in_place;
            #[cfg(feature = "debug-mode")]
            {
                let mut rec = None;
                if crate::debug_aid::registry().erase(ptr, &mut rec) {
                    let mut r = rec.unwrap();
                    r.size = new_size; // logical size changed!
                    r.usable = needed - core::mem::size_of::<LargeAllocHeader>();
                    let mut existing = None;
                    crate::debug_aid::registry().insert(r, &mut existing);
                }
                let usable = needed - core::mem::size_of::<LargeAllocHeader>();
                crate::debug_aid::debug_check::fill_rear_red_zone(
                    (ptr as *mut u8).add(new_size),
                    usable - new_size,
                );
            }
            return ptr;
        }
        // Small shrink falls through to the generic copy path.
    } else if is_large {
        // ---- Large growth: try to grow in place first -------------------
        let header =
            (ptr as *mut u8).sub(core::mem::size_of::<LargeAllocHeader>()) as *mut LargeAllocHeader;
        let Some(needed) =
            page_round_up_checked(new_size, core::mem::size_of::<LargeAllocHeader>())
        else {
            // Impossible request size; fail with the original allocation
            // left valid (documented realloc failure contract).
            set_errno(libc::ENOMEM);
            return core::ptr::null_mut();
        };
        if needed > (*header).alloc_size {
            #[cfg(all(target_os = "linux", not(feature = "winva-emulation")))]
            {
                // Capture BEFORE mremap: on success 'header' may be unmapped
                // (MREMAP_MAYMOVE) or alias the new header.
                let old_span = (*header).alloc_size;
                // Pooled spans skip mremap growth: the kernel could grow the
                // mapping in place into bump space the pool will hand out
                // again later (overlap hazard), or move it (leaving a hole in
                // the chunk). The copy path is safe for both; spans > 2 MB
                // are never pooled and keep the zero-copy fast path. The
                // mremap fast paths are also skipped under FASTALLOC_UNDER_TSAN
                // (see mremap_fast_paths_enabled).
                if !os_memory::is_pool_backed(header.cast::<u8>()) && mremap_fast_paths_enabled() {
                    // The old-size argument is the pre-captured 'old_span',
                    // NOT a re-read of header->alloc_size: a successful
                    // MAYMOVE unmaps the old range, so the old header is gone
                    // once the call returns and must not be read again.
                    let grown = linux_mremap::mremap(
                        header.cast(),
                        old_span,
                        needed,
                        linux_mremap::MREMAP_MAYMOVE,
                    );
                    if grown != linux_mremap::map_failed() {
                        // The span is at a new address: recorded before
                        // anything is read or written through it.
                        note_heap_mapping(grown, needed);
                        let new_header = grown as *mut LargeAllocHeader;
                        let new_ptr =
                            (new_header as *mut u8).add(core::mem::size_of::<LargeAllocHeader>());
                        (*new_header).slab = K_LARGE_LIVE_MAGIC as *mut c_void;
                        (*new_header).alloc_size = needed;
                        // Keep live-bytes in step with the span (fast_free
                        // counts the GROWN span; the original malloc counted
                        // the ORIGINAL span). 'old_span' is read from the
                        // pre-mremap header: after a MAYMOVE the old header
                        // is unmapped and must not be touched.
                        stats::count_large_alloc(0, needed - old_span);
                        #[cfg(feature = "debug-mode")]
                        {
                            let mut rec = None;
                            if crate::debug_aid::registry().erase(ptr, &mut rec) {
                                let mut r = rec.unwrap();
                                r.ptr = new_ptr.cast();
                                r.size = new_size; // logical size changed!
                                r.usable = needed - core::mem::size_of::<LargeAllocHeader>();
                                let mut existing = None;
                                crate::debug_aid::registry().insert(r, &mut existing);
                            }
                            let usable = needed - core::mem::size_of::<LargeAllocHeader>();
                            crate::debug_aid::debug_check::fill_rear_red_zone(
                                new_ptr.add(new_size),
                                usable - new_size,
                            );
                        }
                        return new_ptr.cast();
                    }
                    // mremap failed: fall through to the copy path.
                }
            }
        } else {
            // Same page count: the span already has room (old behaviour).
            #[cfg(feature = "debug-mode")]
            {
                let mut rec = None;
                if crate::debug_aid::registry().erase(ptr, &mut rec) {
                    let mut r = rec.unwrap();
                    r.size = new_size;
                    let mut existing = None;
                    crate::debug_aid::registry().insert(r, &mut existing);
                }
                let h = (ptr as *mut u8).sub(core::mem::size_of::<LargeAllocHeader>())
                    as *mut LargeAllocHeader;
                let usable = (*h).alloc_size - core::mem::size_of::<LargeAllocHeader>();
                crate::debug_aid::debug_check::fill_rear_red_zone(
                    (ptr as *mut u8).add(new_size),
                    usable - new_size,
                );
            }
            return ptr;
        }
    }

    // ---- Generic path: allocate, copy, free ------------------------------
    let new_ptr = fast_malloc(new_size);
    // The old block stays live and unchanged; ENOMEM is what a failed
    // resize reports.
    if new_ptr.is_null() {
        return report_allocation_failure();
    }
    #[cfg(feature = "debug-mode")]
    {
        // Copy only the user's active bytes.
        let mut copy_bytes = old_size;
        let mut rec = None;
        if crate::debug_aid::registry().erase(ptr, &mut rec) {
            copy_bytes = rec.unwrap().size;
            // Re-insert: fast_free below expects the record to be live.
            let r = rec.unwrap();
            let mut existing = None;
            crate::debug_aid::registry().insert(r, &mut existing);
        }
        core::ptr::copy_nonoverlapping(
            ptr.cast::<u8>(),
            new_ptr.cast::<u8>(),
            copy_bytes.min(new_size),
        );
    }
    #[cfg(not(feature = "debug-mode"))]
    {
        core::ptr::copy_nonoverlapping(
            ptr.cast::<u8>(),
            new_ptr.cast::<u8>(),
            old_size.min(new_size),
        );
    }
    fast_free(ptr);
    new_ptr
}

// Shrunk-in-place debug bookkeeping (a no-op outside debug builds, matching
// the C++ debug_keep closure).
#[cfg(feature = "debug-mode")]
unsafe fn debug_keep_span(ptr: *mut c_void, new_size: usize, span_usable: usize) {
    debug_update_kept_large_span(ptr, new_size, span_usable);
}
#[cfg(not(feature = "debug-mode"))]
unsafe fn debug_keep_span(_ptr: *mut c_void, _new_size: usize, _span_usable: usize) {}

// ===========================================================================
// Aligned allocation
// ===========================================================================
/// Allocates memory aligned to `alignment` bytes.
///
/// # Safety
/// `alignment` must be a power of two (16 <= alignment <= 4096; smaller
/// values are promoted to the natural 16-byte alignment). The returned
/// pointer must be freed with [`fast_free`].
pub unsafe fn fast_aligned_alloc(alignment: usize, size: usize) -> *mut c_void {
    let mut size = size;
    if size == 0 {
        size = 1; // zero-size policy: unique pointer
    }

    // Validate: power of two, sane range. An alignment the allocator does
    // not support reports EINVAL, like the C11 aligned allocation functions.
    let mut alignment = alignment;
    if alignment == 0 || (alignment & (alignment - 1)) != 0 {
        set_errno(libc::EINVAL);
        return core::ptr::null_mut();
    }
    if alignment < ALIGNMENT {
        alignment = ALIGNMENT; // natural minimum
    }
    if alignment > MAX_ALIGNMENT {
        set_errno(libc::EINVAL);
        return core::ptr::null_mut();
    }

    if alignment <= ALIGNMENT {
        return fast_malloc(size); // already 16-byte aligned
    }

    // Over-allocate so the stash (32 bytes) plus alignment slack fits inside
    // the raw block's user region. (The addition wraps by definition in the
    // C++ and is detected below; wrapping_add keeps dev builds from
    // panicking on the same probe sizes.)
    let raw_size = size.wrapping_add(alignment).wrapping_add(32);
    if raw_size < size {
        return report_allocation_failure();
    }

    let raw = fast_malloc(raw_size);
    if raw.is_null() {
        return report_allocation_failure();
    }

    let aligned = ((raw as usize + 32 + alignment - 1) & !(alignment - 1)) as *mut u8;

    // Stash: [alignment][raw][ALIGN_MAGIC][size]
    core::ptr::write_unaligned(aligned.sub(32) as *mut usize, alignment);
    core::ptr::write_unaligned(aligned.sub(24) as *mut *mut c_void, raw);
    core::ptr::write_unaligned(aligned.sub(16) as *mut usize, ALIGN_MAGIC);
    core::ptr::write_unaligned(aligned.sub(8) as *mut usize, size);

    #[cfg(feature = "debug-mode")]
    {
        // Track the ALIGNED pointer (replacing the raw record fast_malloc
        // made).
        let mut rec = None;
        if crate::debug_aid::registry().erase(raw, &mut rec) {
            let mut r = rec.unwrap();
            r.ptr = aligned.cast();
            r.size = size;
            // 'usable' stays the raw block's: the aligned free and realloc
            // paths locate the rear red zone from the raw base.
            let mut existing = None;
            crate::debug_aid::registry().insert(r, &mut existing);
        }
    }
    aligned.cast()
}

// ===========================================================================
// Diagnostics entry points
// ===========================================================================
/// A snapshot of allocator statistics (see the C++ FastAllocStats).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FastAllocStats {
    // Lifetime counters (always maintained).
    pub small_allocs: usize,
    pub small_frees: usize,
    pub large_allocs: usize,
    pub large_frees: usize,
    pub reallocs: usize,

    // Live memory. Exact under debug-mode (registry-backed); approximate
    // otherwise (relaxed atomics).
    pub current_live_blocks: usize,
    pub current_live_bytes: usize,
    pub peak_live_blocks: usize,
    pub peak_live_bytes: usize,

    // OS interaction.
    pub os_alloc_calls: usize,
    pub os_free_calls: usize,
    pub os_bytes_live: usize,
    pub page_cache_hits: usize,
    pub page_cache_bytes: usize, // bytes currently parked in the page cache
    pub page_cache_evictions: usize,

    // Concurrency instrumentation.
    pub tls_cache_misses: usize,
    pub pending_queue_pushes: usize,
    pub thread_caches_created: usize,
    pub thread_caches_destroyed: usize,
}

/// Returns a snapshot of allocator statistics. The calling thread's pending
/// counters are flushed first. Counters of other threads are included as of
/// their last flush.
pub fn fast_alloc_stats() -> FastAllocStats {
    unsafe {
        TlsCache::flush_stats(tls());
    }
    let mut out = FastAllocStats::default();
    stats::snapshot(&mut out);
    out
}

/// Prints every live allocation (leak report) to stderr. Exact only under
/// the `debug-mode` feature; prints a notice otherwise.
pub fn fast_alloc_dump_leaks() {
    crate::debug_aid::fast_dump_leaks_impl();
}

/// Returns the memory of the global page cache to the operating system.
pub fn fast_alloc_purge() {
    instance().purge_page_cache();
}

/// Flushes the calling thread's block and large caches to the global heap.
pub fn fast_alloc_purge_thread_cache() {
    unsafe {
        TlsCache::flush_to_global_heap(tls());
    }
}

/// Diagnostic pointer scan: inspects allocator head arrays for any internal
/// pointers that fall inside [lo, hi), reporting their locations.
pub fn fast_alloc_audit_pointers(lo: *const c_void, hi: *const c_void) {
    use std::io::Write;
    if lo.is_null() || hi.is_null() || lo >= hi {
        return;
    }
    let _ = writeln!(
        std::io::stderr(),
        "[fastalloc-audit] scanning allocator head arrays for pointers into [{:p}, {:p})",
        lo,
        hi
    );
    // Forensic reads only (fixed head arrays, no foreign dereferences): safe
    // while the allocator is in any state.
    let mut hits = audit_current_thread_cache(lo, hi);
    hits += instance().audit_pointers(lo, hi);
    if hits == 0 {
        let _ = writeln!(
            std::io::stderr(),
            "[fastalloc-audit] no allocator head pointer targets the region (writer held its \
             pointer only transiently, e.g. register/stack, or the corrupted link is \
             mid-list)"
        );
    } else {
        let _ = writeln!(
            std::io::stderr(),
            "[fastalloc-audit] {} pointer(s) target the region - the listed structure(s) are \
             the corruption carriers",
            hits
        );
    }
}

/// Sets the runtime log level: 0=off 1=error 2=warning 3=info 4=debug 5=trace.
/// Requires a build with the `logging` feature; no-op otherwise.
pub fn fast_alloc_log_set_level(level: i32) {
    let level = level.clamp(0, 5);
    crate::debug_aid::log_set_level(match level {
        0 => LogLevel::Off,
        1 => LogLevel::Error,
        2 => LogLevel::Warning,
        3 => LogLevel::Info,
        4 => LogLevel::Debug,
        _ => LogLevel::Trace,
    });
}

/// Returns the effective runtime log level (0..5). In builds without the
/// `logging` feature the answer is always 0 (C++ `LogGetLevel` port).
pub fn fast_alloc_log_get_level() -> i32 {
    crate::debug_aid::log_get_level() as i32
}
