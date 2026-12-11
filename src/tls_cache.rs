//! Port of `src/tls_cache.h` + `src/tls_cache.cpp`.
//!
//! The thread cache: 512 block bins with adaptive refill, a 64-class large
//! span cache, hot-path statistics batching, and the thread-lifecycle
//! machinery (native TLS key with destructor, retired-cache recycling pool).
//!
//! The fast-path TLS pointer (`fast_path_cache` in the C++) is a
//! const-initialized thread-local `Cell` (direct TLS access, no destructor,
//! no allocation); the authoritative registration that runs the destructor
//! is a pthread key on POSIX / FLS on Windows, exactly as in the original.

#![allow(dead_code)]

use core::cell::{Cell, UnsafeCell};
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::config::{
    is_plausible_heap_ptr, large_size_to_class, CACHE_LIMITS, K_LARGE_LIVE_MAGIC,
    NUM_LARGE_CLASSES, NUM_SIZE_CLASSES,
};
use crate::debug_aid::stats;
use crate::global_heap::{instance, SpinLock};
use crate::os_memory;
#[allow(unused_imports)]
// block_live_stamp / block_free_stamp are used only outside `debug-mode`
use crate::slab::{block_free_stamp, block_live_stamp, FreeBlock};

// ===========================================================================
// Invariant checking and telemetry for TLS bins
// ===========================================================================
// Read-prefetch hint (__builtin_prefetch(curr, 0, 1) port: prefetcht0 on
// x86, prfm on aarch64, a no-op elsewhere).
#[inline(always)]
fn prefetch_read(p: *const u8) {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    unsafe {
        core::arch::asm!(
            "prefetcht0 [{0}]",
            in(reg) p,
            options(readonly, preserves_flags, nostack)
        );
    }
    #[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
    unsafe {
        core::arch::asm!("prfm pldl1strm, [{0}]", in(reg) p, options(readonly, preserves_flags, nostack));
    }
    #[cfg(not(any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "arm64ec"
    )))]
    {
        let _ = p;
    }
}

static G_REJECTED_FREES: AtomicUsize = AtomicUsize::new(0);
static G_BIN_HEAL_EVENTS: AtomicUsize = AtomicUsize::new(0);

/// Diagnostic for a free the thread cache refused: printed on the first
/// rejection only (the counter keeps counting).
pub fn report_rejected_free(class_index: usize, block: *const c_void, reason: &str) {
    use std::io::Write;
    let n = G_REJECTED_FREES.fetch_add(1, Ordering::Relaxed) + 1;
    if n == 1 {
        let _ = writeln!(
            std::io::stderr(),
            "[fastalloc-invariant] free of {:p} rejected: {} (class={}). The pointer is left \
             alone and the free list is intact. Total rejected frees={}, heals={}",
            block,
            reason,
            class_index,
            n,
            G_BIN_HEAL_EVENTS.load(Ordering::Relaxed)
        );
    }
}

/// Logs diagnostic information once when a bin head contains an invalid
/// pointer.
pub fn report_bin_head_corruption(class_index: usize, bad_head: usize) {
    use std::io::Write;
    static REPORTED: AtomicBool = AtomicBool::new(false);
    if !REPORTED.swap(true, Ordering::Relaxed) {
        let _ = writeln!(
            std::io::stderr(),
            "[fastalloc-invariant] corrupt TLS bin head: class={} head={:#x} (not a plausible \
             block address). Bin re-derived from a fresh batch, allocator state protected.",
            class_index,
            bad_head
        );
    }
}

/// Logs diagnostic information once when a freelist link fails pointer
/// plausibility.
pub fn report_wild_freelist_link(where_: &str, class_index: usize, bad_link: usize) {
    use std::io::Write;
    static REPORTED: AtomicBool = AtomicBool::new(false);
    if !REPORTED.swap(true, Ordering::Relaxed) {
        let _ = writeln!(
            std::io::stderr(),
            "[fastalloc-invariant] wild freelist value at {}: class={} value={:#x} (not a \
             plausible block address: outside the address range of the allocator's memory, or \
             not 16-byte aligned). Dropped, allocator state protected.",
            where_,
            class_index,
            bad_link
        );
    }
}

fn print_invariant_event(kind: &str, class_index: usize, claimed: u32, actual: usize) {
    use std::io::Write;
    let _ = writeln!(
        std::io::stderr(),
        "[fastalloc-invariant] {}: class={} count={} list={}. The bin's count disagrees with \
         its list; the list is flushed to the global heap and the count reset. Total rejected \
         frees={}, heals={}",
        kind,
        class_index,
        claimed,
        actual,
        G_REJECTED_FREES.load(Ordering::Relaxed),
        G_BIN_HEAL_EVENTS.load(Ordering::Relaxed)
    );
}

// ===========================================================================
// TLSCache recycling pool (thread lifecycle)
//
// A fresh cache is a page-rounded mapping: three first-touch page faults to
// initialise and an unmap to release. Retired caches are parked in a small
// lock-guarded pool instead and re-used by new threads, so a thread
// lifecycle normally costs two lock-guarded pointer moves and no syscall at
// all. The pool is capped (32 x ~12 KB = 384 KB worst case); a cache that
// does not fit, or that arrives during process shutdown, is returned to the
// OS.
// ===========================================================================
const CACHE_POOL_CAP: usize = 32;

struct CachePool {
    lock: SpinLock,
    slots: UnsafeCell<[*mut TlsCache; CACHE_POOL_CAP]>,
    count: AtomicUsize, // relaxed: fast-path emptiness hint + locked truth
}
unsafe impl Sync for CachePool {}

static CACHE_POOL: CachePool = CachePool {
    lock: SpinLock::new(),
    slots: UnsafeCell::new([core::ptr::null_mut(); CACHE_POOL_CAP]),
    count: AtomicUsize::new(0),
};

impl CachePool {
    unsafe fn push(&self, c: *mut TlsCache) {
        self.lock.acquire();
        if self.count.load(Ordering::Relaxed) < CACHE_POOL_CAP {
            let n = self.count.load(Ordering::Relaxed);
            (*self.slots.get())[n] = c;
            self.count.fetch_add(1, Ordering::Relaxed);
            self.lock.release();
        } else {
            self.lock.release();
            free_cache_storage(c);
        }
    }

    unsafe fn pop(&self) -> *mut TlsCache {
        if self.count.load(Ordering::Relaxed) == 0 {
            return core::ptr::null_mut(); // hint, racy-safe
        }
        self.lock.acquire();
        let mut c: *mut TlsCache = core::ptr::null_mut();
        let n = self.count.load(Ordering::Relaxed);
        if n > 0 {
            c = (*self.slots.get())[n - 1];
            self.count.store(n - 1, Ordering::Relaxed);
        }
        self.lock.release();
        c
    }
}

// Gives a cache's storage back to the OS, together with the pending-stats
// slot it owns (a pooled cache keeps its slot for its next thread).
unsafe fn free_cache_storage(cache: *mut TlsCache) {
    stats::release_pending_slot((*cache).stats_slot);
    let page_size = os_memory::page_size();
    let alloc_size = (core::mem::size_of::<TlsCache>() + page_size - 1) & !(page_size - 1);
    os_memory::free_pages(cache.cast::<u8>(), alloc_size);
}

// Park a retired cache in the pool or return to the OS.
// flushed_ok == false is the shutdown path: the destructor was skipped
// (other statics may be mid-teardown) and the raw storage is freed
// directly. VirtualFree / munmap are exit-safe, and the pool is never used.
unsafe fn recycle_or_free_cache(cache: *mut TlsCache, flushed_ok: bool) {
    if flushed_ok {
        CACHE_POOL.push(cache);
        return;
    }
    free_cache_storage(cache);
}

// ===========================================================================
// TLS key management
// ===========================================================================
// Fast path: direct TLS cell (const-init, no destructor, no allocation).
thread_local! {
    static FAST_PATH_CACHE: Cell<*mut TlsCache> = const { Cell::new(core::ptr::null_mut()) };
}

#[inline]
fn set_fast_path(p: *mut TlsCache) {
    FAST_PATH_CACHE.with(|c| c.set(p));
}

unsafe fn tls_cache_on_thread_exit(ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }
    let cache = ptr as *mut TlsCache;
    let process_exiting = instance().is_shutting_down();
    let mut flushed_ok = true;
    if !process_exiting {
        // flush cached blocks back to the global heap
        TlsCache::flush_stats(cache);
        TlsCache::flush_to_global_heap(cache);
    } else {
        // Shutting down: skip the flush (statics may be mid-teardown); the
        // storage is freed directly by recycle_or_free_cache.
        flushed_ok = false;
    }
    set_fast_path(core::ptr::null_mut());
    stats::count_tls_destroy();
    recycle_or_free_cache(cache, flushed_ok);
}

extern "C" fn tls_destructor(ptr: *mut c_void) {
    unsafe { tls_cache_on_thread_exit(ptr) }
}

#[cfg(windows)]
extern "system" {
    fn FlsAlloc(cb: Option<unsafe extern "system" fn(*mut c_void)>) -> u32;
    fn FlsGetValue(index: u32) -> *mut c_void;
    fn FlsSetValue(index: u32, data: *mut c_void) -> i32;
}
#[cfg(windows)]
const FLS_OUT_OF_INDEXES: u32 = 0xFFFF_FFFF;
#[cfg(windows)]
unsafe extern "system" fn fls_cleanup(ptr: *mut c_void) {
    tls_cache_on_thread_exit(ptr);
}

static TLS_KEY: std::sync::OnceLock<usize> = std::sync::OnceLock::new();

#[cfg(not(windows))]
fn init_tls_key() -> usize {
    use std::io::Write;
    let mut key: libc::pthread_key_t = 0;
    let rc = unsafe { libc::pthread_key_create(&mut key, Some(tls_destructor)) };
    if rc != 0 {
        // A zero-initialized key is a valid key number that can belong to
        // another library; fail loudly instead of corrupting.
        let _ = std::io::stderr().write_all(
            b"FastAlloc FATAL: pthread_key_create failed. Refusing to continue with broken \
             TLS - aborting.\n",
        );
        std::process::abort();
    }
    key as usize
}

#[cfg(windows)]
fn init_tls_key() -> usize {
    use std::io::Write;
    let key = unsafe { FlsAlloc(Some(fls_cleanup)) };
    if key == FLS_OUT_OF_INDEXES {
        let _ = std::io::stderr().write_all(
            b"FastAlloc FATAL: FlsAlloc failed (no FLS slots left). Refusing to continue with \
             broken TLS - aborting.\n",
        );
        std::process::abort();
    }
    key as usize
}

/// Port of TLSCache::GetFast().
#[inline]
pub fn tls() -> *mut TlsCache {
    let p = FAST_PATH_CACHE.with(|c| c.get());
    if !p.is_null() {
        return p;
    }
    get_slow()
}

/// Port of TLSCache::GetSlow().
pub fn get_slow() -> *mut TlsCache {
    let key = *TLS_KEY.get_or_init(init_tls_key);
    #[cfg(windows)]
    let val = unsafe { FlsGetValue(key as u32) };
    #[cfg(not(windows))]
    let val = unsafe { libc::pthread_getspecific(key as libc::pthread_key_t) };
    if !val.is_null() {
        let cache = val as *mut TlsCache;
        set_fast_path(cache);
        return cache;
    }
    let page_size = os_memory::page_size();
    let alloc_size = (core::mem::size_of::<TlsCache>() + page_size - 1) & !(page_size - 1);
    // Recycle a retired cache when possible: no mmap, no first-touch faults.
    let mut mem = unsafe { CACHE_POOL.pop() }.cast::<u8>();
    let fresh = mem.is_null();
    if fresh {
        mem = os_memory::allocate_pages(alloc_size);
    }
    if mem.is_null() {
        use std::io::Write;
        let _ = std::io::stderr()
            .write_all(b"FastAlloc FATAL: cannot map memory for thread cache - aborting.\n");
        std::process::abort();
    }
    let cache = mem.cast::<TlsCache>();
    if fresh {
        // A pooled cache keeps the pending-stats slot of its previous thread.
        unsafe { (*cache).stats_slot = stats::acquire_pending_slot() };
    }
    unsafe { TlsCache::init(cache) };
    #[cfg(windows)]
    let rc = unsafe { FlsSetValue(key as u32, cache.cast::<c_void>()) } == 0;
    #[cfg(not(windows))]
    let rc =
        unsafe { libc::pthread_setspecific(key as libc::pthread_key_t, cache.cast::<c_void>()) }
            != 0;
    if rc {
        // Degrade gracefully: this thread keeps a working cache through the
        // fast-path cell, but the destructor will never run - log it.
        use std::io::Write;
        let _ = std::io::stderr().write_all(
            b"FastAlloc ERROR: TLS registration failed; thread cache will not be reclaimed at \
             thread exit (memory retention).\n",
        );
    }
    set_fast_path(cache);
    cache
}

// ===========================================================================
// TLSCache
// ===========================================================================
#[repr(C)]
struct CacheBin {
    head: *mut FreeBlock,
    count: u32,
    next_refill: u32,
}
const _: () = assert!(core::mem::size_of::<CacheBin>() == 16);

// Large-span cache entry; overlays LargeAllocHeader (slab slot <-> next).
#[repr(C)]
struct LargeFreeEntry {
    next: *mut LargeFreeEntry,
    alloc_size: usize,
}

// ------------------------------------------------------------------
// Hot-path statistics batching: plain increments (no atomics!)
// accumulated per thread and flushed to the global counters every
// K_STATS_FLUSH_OPS operations, at stats() calls and at thread exit.
//
// The unpublished part of the batch is mirrored on every operation into the
// cache's pending slot, a cache line only this thread writes (relaxed
// stores), so that a snapshot on another thread still sees the operations
// of a thread that has stopped short of a flush (see debug_aid::stats).
// ------------------------------------------------------------------
const K_STATS_FLUSH_OPS: u64 = 256;

#[repr(C)]
#[derive(Clone, Copy)]
struct LocalStats {
    small_allocs: u64,
    small_frees: u64,
    large_allocs: u64,
    large_frees: u64,
    reallocs: u64,
    // Allocated bytes minus freed bytes of the batch: only the net value
    // moves the process-wide live-bytes counter.
    live_bytes: i64,
    ops: u64,
}
impl LocalStats {
    const fn zeroed() -> Self {
        LocalStats {
            small_allocs: 0,
            small_frees: 0,
            large_allocs: 0,
            large_frees: 0,
            reallocs: 0,
            live_bytes: 0,
            ops: 0,
        }
    }
}

#[repr(C)]
pub struct TlsCache {
    bins: [CacheBin; NUM_SIZE_CLASSES],
    arena_index: u32,
    // The live and free state stamps of this process, resolved once per
    // thread: the hot paths then compare against a word kept beside the
    // bins instead of deriving the stamp on every call.
    #[cfg(not(feature = "debug-mode"))]
    live_stamp: u32,
    #[cfg(not(feature = "debug-mode"))]
    free_stamp: u32,
    large_free_bins: [*mut LargeFreeEntry; NUM_LARGE_CLASSES],
    large_counts: [usize; NUM_LARGE_CLASSES],
    stats: LocalStats,
    // Mirror of the unpublished part of `stats` (debug_aid::stats::
    // PendingSlot); null only when the process ran out of slots, in which
    // case every operation publishes its batch at once.
    stats_slot: *mut stats::PendingSlot,
}

impl TlsCache {
    unsafe fn init(cache: *mut TlsCache) {
        for i in 0..NUM_SIZE_CLASSES {
            let bin = core::ptr::addr_of_mut!((*cache).bins[i]);
            (*bin).head = core::ptr::null_mut();
            (*bin).count = 0;
            (*bin).next_refill = 0;
        }
        (*cache).arena_index = instance().get_next_arena();
        stats::count_tls_create();
        #[cfg(not(feature = "debug-mode"))]
        {
            (*cache).live_stamp = crate::slab::block_live_stamp();
            (*cache).free_stamp = crate::slab::block_free_stamp();
        }
        for i in 0..NUM_LARGE_CLASSES {
            (*cache).large_free_bins[i] = core::ptr::null_mut();
            (*cache).large_counts[i] = 0;
        }
        (*cache).stats = LocalStats::zeroed();
        if !(*cache).stats_slot.is_null() {
            (*(*cache).stats_slot).clear();
        }
        #[cfg(feature = "logging")]
        if crate::debug_aid::log_enabled(crate::debug_aid::LogLevel::Debug) {
            crate::debug_aid::log_event(
                crate::debug_aid::LogLevel::Debug,
                "tls-create",
                format!("cache={:p} arena={}", cache, (*cache).arena_index),
            );
        }
    }

    // ------------------------------------------------------------------
    // Small blocks
    // ------------------------------------------------------------------
    #[inline]
    pub unsafe fn allocate_block(cache: *mut TlsCache, class_index: usize) -> *mut FreeBlock {
        let bin = core::ptr::addr_of_mut!((*cache).bins[class_index]);
        let block = (*bin).head;
        // Verify head pointer plausibility before dereferencing next pointer.
        if is_plausible_heap_ptr(block.cast()) {
            (*bin).head = (*block).next;
            (*bin).count -= 1;
            #[cfg(not(feature = "debug-mode"))]
            {
                (*block).canary = (*cache).live_stamp; // user handoff: mark live
            }
            return block;
        }
        if !block.is_null() {
            // Reset bin and route to slow path if bin head holds an invalid
            // pointer.
            report_bin_head_corruption(class_index, block as usize);
            (*bin).head = core::ptr::null_mut();
            (*bin).count = 0;
            (*bin).next_refill = 0;
        }
        Self::allocate_block_slow(cache, class_index)
    }

    /// Links a block into the bin of its size class. Returns false, having
    /// changed nothing, when the block is not live - it already sits on a
    /// free list, or was never issued - so that the caller does not account
    /// for a free that did not happen.
    #[inline]
    pub unsafe fn deallocate_block(
        cache: *mut TlsCache,
        class_index: usize,
        block: *mut FreeBlock,
    ) -> bool {
        // Validate block pointer plausibility before linking into bin.
        if !is_plausible_heap_ptr(block.cast()) {
            report_wild_freelist_link("deallocate_block(push)", class_index, block as usize);
            return false;
        }
        #[cfg(not(feature = "debug-mode"))]
        {
            // The canary dword carries the live/free state: a block is
            // stamped live when it is handed out and free when it is linked
            // into any free container. Only a live block may be freed,
            // wherever it sits on the list; a block that is not live is
            // dropped and reported, and the bin stays intact.
            if (*block).canary != (*cache).live_stamp {
                report_rejected_free(
                    class_index,
                    block.cast(),
                    "the block is not live (already freed, or never issued)",
                );
                return false;
            }
            (*block).canary = (*cache).free_stamp;
        }
        let bin = core::ptr::addr_of_mut!((*cache).bins[class_index]);
        if (*bin).head == block {
            // Unreachable for a block that passed the state check, because
            // the head of a bin is free, not live. Kept as a second line of
            // defence.
            report_rejected_free(
                class_index,
                block.cast(),
                "the block already heads the free list of its class",
            );
            return false;
        }
        (*block).next = (*bin).head;
        (*bin).head = block;
        (*bin).count += 1;

        if (*bin).count as usize >= CACHE_LIMITS[class_index] as usize {
            Self::deallocate_block_slow(cache, class_index);
        }
        true
    }

    pub unsafe fn allocate_block_slow(cache: *mut TlsCache, class_index: usize) -> *mut FreeBlock {
        stats::count_tls_misses();
        let max_cache = CACHE_LIMITS[class_index] as usize;

        // Adaptive refill: start at initial refill target and double on
        // consecutive misses, capped at max_cache/2.
        let bin = core::ptr::addr_of_mut!((*cache).bins[class_index]);
        let mut target_count = (*bin).next_refill as usize;
        if target_count == 0 {
            target_count = 16; // kInitialRefill
        }
        let mut hard_cap = max_cache / 2;
        if hard_cap == 0 {
            hard_cap = 1;
        }
        if target_count > hard_cap {
            target_count = hard_cap;
        }
        (*bin).next_refill = if target_count * 2 <= hard_cap {
            (target_count * 2) as u32
        } else {
            hard_cap as u32
        };

        let mut actual_count = 0usize;
        let batch_head = instance().allocate_batch(
            class_index,
            target_count,
            &mut actual_count,
            (*cache).arena_index,
        );

        if batch_head.is_null() {
            return core::ptr::null_mut();
        }

        // Verify batch head plausibility before dereferencing.
        if !is_plausible_heap_ptr(batch_head.cast()) {
            report_wild_freelist_link(
                "allocate_block_slow(batch head)",
                class_index,
                batch_head as usize,
            );
            return core::ptr::null_mut();
        }

        // Prefetch walk over the first four plausible links
        // (__builtin_prefetch port: _prefetcht0 on x86, a plain read barrier
        // elsewhere).
        let mut curr = batch_head;
        let mut steps = 0;
        while steps < 4 && !curr.is_null() {
            prefetch_read(curr.cast::<u8>());
            // Stop the prefetch walk at the first non-plausible pointer.
            let nxt = (*curr).next;
            curr = if is_plausible_heap_ptr(nxt.cast()) {
                nxt
            } else {
                core::ptr::null_mut()
            };
            steps += 1;
        }

        let block = batch_head;
        // Verify next pointer plausibility before updating bin head.
        let mut rest = (*block).next;
        if !rest.is_null() && !is_plausible_heap_ptr(rest.cast()) {
            report_wild_freelist_link("allocate_block_slow(pop rest)", class_index, rest as usize);
            rest = core::ptr::null_mut();
            if actual_count > 1 {
                actual_count = 1;
            }
        }
        let bin = core::ptr::addr_of_mut!((*cache).bins[class_index]);
        (*bin).head = rest;
        (*bin).count = (actual_count - 1) as u32;

        #[cfg(not(feature = "debug-mode"))]
        {
            (*block).canary = (*cache).live_stamp; // user handoff: mark live
        }
        block
    }

    pub unsafe fn deallocate_block_slow(cache: *mut TlsCache, class_index: usize) {
        let max_cache = CACHE_LIMITS[class_index] as usize;
        let mut batch_size = max_cache / 2;
        if batch_size == 0 {
            batch_size = 1;
        }

        let bin = core::ptr::addr_of_mut!((*cache).bins[class_index]);
        let head = (*bin).head;

        // Bounded, plausibility-guarded batch walk.
        let mut curr = head;
        let mut walked = 1usize; // nodes in [head, curr]
        while walked < batch_size && !curr.is_null() {
            let mut nxt = (*curr).next;
            if !nxt.is_null() && !is_plausible_heap_ptr(nxt.cast()) {
                report_wild_freelist_link("deallocate_block_slow(walk)", class_index, nxt as usize);
                nxt = core::ptr::null_mut(); // treat as list end -> heal path flushes
            }
            curr = nxt;
            walked += 1;
        }

        if curr.is_null() {
            // Invariant broken: the real list length is walked-1 while
            // bin.count claimed >= CACHE_LIMITS[class_index]. Heal: flush
            // the ENTIRE real list, re-derive count from reality, reset the
            // refill ramp, keep this thread cache fully serviceable.
            if G_BIN_HEAL_EVENTS.fetch_add(1, Ordering::Relaxed) == 0 {
                print_invariant_event(
                    "bin count/list divergence",
                    class_index,
                    (*bin).count,
                    walked - 1,
                );
            }
            (*bin).head = core::ptr::null_mut();
            (*bin).count = 0;
            (*bin).next_refill = 0;
            instance().deallocate_batch_class(class_index, head);
            return;
        }

        (*bin).head = (*curr).next;
        (*curr).next = core::ptr::null_mut();
        (*bin).count -= batch_size as u32;

        // Class-aware hand-off: the whole batch is known single-class (it
        // came from one TLS bin), so the 512-entry per-class split is
        // skipped entirely; the arena split is still per-block because a
        // bin may hold blocks foreign to this thread's arena.
        instance().deallocate_batch_class(class_index, head);
    }

    // ------------------------------------------------------------------
    // Large Allocation Cache
    // ------------------------------------------------------------------
    // Per-class retention cap: about 2 MB of spans per large class per
    // thread, between 4 and 64 entries. 'size' is the page-rounded span
    // size. The floor of 4 holds whatever the span size.
    fn max_large_cache_size(size: usize) -> usize {
        let count = (2 * 1024 * 1024) / if size != 0 { size } else { 1 };
        count.clamp(4, 64)
    }

    pub unsafe fn allocate_large_cached(cache: *mut TlsCache, size: usize) -> *mut u8 {
        let cls = large_size_to_class(size);
        let mut pp = core::ptr::addr_of_mut!((*cache).large_free_bins[cls]);
        while !(*pp).is_null() {
            // Validate the entry with the plausibility predicate before
            // dereferencing.
            if !is_plausible_heap_ptr((*pp).cast()) {
                report_wild_freelist_link("allocate_large_cached(walk)", cls, (*pp) as usize);
                *pp = core::ptr::null_mut(); // cut off wild tail
                continue;
            }
            if (*(*pp)).alloc_size >= size {
                let entry = *pp;
                *pp = (*entry).next;
                (*cache).large_counts[cls] -= 1;

                let header = entry.cast::<crate::config::LargeAllocHeader>();
                (*header).slab = K_LARGE_LIVE_MAGIC as *mut c_void;
                (*header).alloc_size = (*entry).alloc_size;
                return (header as *mut u8)
                    .add(core::mem::size_of::<crate::config::LargeAllocHeader>());
            }
            pp = core::ptr::addr_of_mut!((*(*pp)).next);
        }

        let mem = instance().allocate_large(size);
        if !mem.is_null() {
            let header = mem.cast::<crate::config::LargeAllocHeader>();
            (*header).slab = K_LARGE_LIVE_MAGIC as *mut c_void;
            (*header).alloc_size = size;
            return mem.add(core::mem::size_of::<crate::config::LargeAllocHeader>());
        }
        core::ptr::null_mut()
    }

    pub unsafe fn deallocate_large_cached(cache: *mut TlsCache, ptr: *mut u8, alloc_size: usize) {
        let cls = large_size_to_class(alloc_size);
        if (*cache).large_counts[cls] < Self::max_large_cache_size(alloc_size) {
            let entry = ptr.cast::<LargeFreeEntry>();
            (*entry).alloc_size = alloc_size;
            (*entry).next = (*cache).large_free_bins[cls];
            (*cache).large_free_bins[cls] = entry;
            (*cache).large_counts[cls] += 1;
        } else {
            instance().deallocate_large(ptr, alloc_size);
        }
    }

    // ------------------------------------------------------------------
    // Flush (thread exit + purge_thread_cache)
    // ------------------------------------------------------------------
    /// Flush every cached block and large entry back to the global heap.
    pub unsafe fn flush_to_global_heap(cache: *mut TlsCache) {
        // Thread-exit deferral cap: small remnants take the lock-free
        // pending hand-off. Bigger bins go through the locked path so their
        // slabs actually drain and empty slabs are returned to the page
        // cache: free-heavy patterns must not leave megabytes parked in
        // pending lists that nobody ever refills.
        const K_DEFER_MAX_BIN: u32 = 64;
        for i in 0..NUM_SIZE_CLASSES {
            let bin = core::ptr::addr_of_mut!((*cache).bins[i]);
            if !(*bin).head.is_null() {
                #[cfg(feature = "debug-mode")]
                Self::audit_bin(cache, i);
                if (*bin).count <= K_DEFER_MAX_BIN {
                    // Lock-free deferred hand-off: the dying thread parks the
                    // bin list on the per-arena pending queue without taking
                    // any class lock or doing per-block slab work (paid
                    // instead by the next thread that refills this class).
                    // Turns thread exit from O(blocks-with-locks) into
                    // O(one CAS).
                    instance().defer_bin_to_pending(i, (*bin).head);
                } else {
                    instance().deallocate_batch_class(i, (*bin).head);
                }
            }
            // Reset all bin fields (head, count, and refill ramp)
            // unconditionally so that any recycled cache instance starts in
            // a clean state. Resetting the adaptive refill ramp too keeps
            // short-lived threads from carving hundreds of virgin slab
            // blocks; long-lived threads ramp back up within a few misses.
            (*bin).head = core::ptr::null_mut();
            (*bin).count = 0;
            (*bin).next_refill = 0;
        }
        for i in 0..NUM_LARGE_CLASSES {
            let mut entry = (*cache).large_free_bins[i];
            while !entry.is_null() {
                let next = (*entry).next;
                instance().deallocate_large(entry.cast::<u8>(), (*entry).alloc_size);
                entry = next;
            }
            (*cache).large_free_bins[i] = core::ptr::null_mut();
            (*cache).large_counts[i] = 0;
        }
    }

    #[cfg(feature = "debug-mode")]
    unsafe fn audit_bin(cache: *mut TlsCache, class_index: usize) {
        // Debug check: verify bin count matches actual linked list length
        // before flushing.
        let bin = core::ptr::addr_of_mut!((*cache).bins[class_index]);
        let mut n = 0usize;
        let mut p = (*bin).head;
        while !p.is_null() {
            n += 1;
            p = (*p).next;
        }
        if n != (*bin).count as usize {
            let mut info = crate::debug_aid::ViolationInfo::new(
                crate::debug_aid::Violation::RegistryInconsistency,
            );
            info.where_ = String::from("TLSCache bin count does not match list length");
            info.size = class_index;
            crate::debug_aid::report_violation(info);
        }
    }

    // ------------------------------------------------------------------
    // Hot-path statistics batching (plain member increments, no atomics!)
    // ------------------------------------------------------------------
    /// Publishes the batch once the flush threshold is reached. A cache
    /// without a pending slot publishes every operation at once: no operation
    /// of any thread may be invisible to a snapshot on another thread.
    #[inline]
    unsafe fn maybe_flush(cache: *mut TlsCache) {
        let st = core::ptr::addr_of_mut!((*cache).stats);
        if (*cache).stats_slot.is_null() || (*st).ops >= K_STATS_FLUSH_OPS {
            Self::flush_stats(cache);
        }
    }
    #[inline]
    pub unsafe fn count_small_alloc(cache: *mut TlsCache, bytes: usize) {
        let st = core::ptr::addr_of_mut!((*cache).stats);
        (*st).small_allocs += 1;
        (*st).live_bytes += bytes as i64;
        (*st).ops += 1;
        if !(*cache).stats_slot.is_null() {
            (*(*cache).stats_slot)
                .store_small_alloc((*st).small_allocs as usize, (*st).live_bytes as isize);
        }
        Self::maybe_flush(cache);
    }
    #[inline]
    pub unsafe fn count_small_free(cache: *mut TlsCache, bytes: usize) {
        let st = core::ptr::addr_of_mut!((*cache).stats);
        (*st).small_frees += 1;
        (*st).live_bytes -= bytes as i64;
        (*st).ops += 1;
        if !(*cache).stats_slot.is_null() {
            (*(*cache).stats_slot)
                .store_small_free((*st).small_frees as usize, (*st).live_bytes as isize);
        }
        Self::maybe_flush(cache);
    }
    #[inline]
    pub unsafe fn count_large_alloc(cache: *mut TlsCache, bytes: usize) {
        let st = core::ptr::addr_of_mut!((*cache).stats);
        (*st).large_allocs += 1;
        (*st).live_bytes += bytes as i64;
        (*st).ops += 1;
        if !(*cache).stats_slot.is_null() {
            (*(*cache).stats_slot)
                .store_large_alloc((*st).large_allocs as usize, (*st).live_bytes as isize);
        }
        Self::maybe_flush(cache);
    }
    #[inline]
    pub unsafe fn count_large_free(cache: *mut TlsCache, bytes: usize) {
        let st = core::ptr::addr_of_mut!((*cache).stats);
        (*st).large_frees += 1;
        (*st).live_bytes -= bytes as i64;
        (*st).ops += 1;
        if !(*cache).stats_slot.is_null() {
            (*(*cache).stats_slot)
                .store_large_free((*st).large_frees as usize, (*st).live_bytes as isize);
        }
        Self::maybe_flush(cache);
    }
    #[inline]
    pub unsafe fn count_realloc(cache: *mut TlsCache) {
        let st = core::ptr::addr_of_mut!((*cache).stats);
        (*st).reallocs += 1;
        (*st).ops += 1;
        if !(*cache).stats_slot.is_null() {
            (*(*cache).stats_slot).store_realloc((*st).reallocs as usize);
        }
        Self::maybe_flush(cache);
    }

    pub unsafe fn flush_stats(cache: *mut TlsCache) {
        let st = core::ptr::addr_of_mut!((*cache).stats);
        if (*st).ops == 0 {
            return;
        }
        // One batch is several independent counter updates; it is published
        // under the stats publication lock so a concurrent fast_alloc_stats()
        // never reads its alloc counters without its free counters, nor the
        // batch both published and still mirrored (see
        // debug_aid::stats::PUBLISH_LOCK).
        let _publication = stats::lock_publication();
        stats::publish_batch(
            (*st).small_allocs,
            (*st).small_frees,
            (*st).large_allocs,
            (*st).large_frees,
            (*st).reallocs,
            (*st).live_bytes,
        );
        *st = LocalStats::zeroed();
        if !(*cache).stats_slot.is_null() {
            (*(*cache).stats_slot).clear();
        }
    }

    /// Diagnostic pointer scan: inspect bin and large-cache heads for
    /// pointers in [lo, hi).
    pub unsafe fn audit_pointers(
        cache: *mut TlsCache,
        lo: *const c_void,
        hi: *const c_void,
    ) -> usize {
        use std::io::Write;
        let low = lo as usize;
        let high = hi as usize;
        let mut hits = 0usize;
        for c in 0..NUM_SIZE_CLASSES {
            let head = (*cache).bins[c].head;
            if (head as usize) >= low && (head as usize) < high {
                let _ = writeln!(
                    std::io::stderr(),
                    "[fastalloc-audit] tls bin class={} head={:p} -> IN RANGE",
                    c,
                    head
                );
                hits += 1;
            }
        }
        for i in 0..NUM_LARGE_CLASSES {
            let entry = (*cache).large_free_bins[i];
            if (entry as usize) >= low && (entry as usize) < high {
                let _ = writeln!(
                    std::io::stderr(),
                    "[fastalloc-audit] tls large bin {} head={:p} -> IN RANGE",
                    i,
                    entry
                );
                hits += 1;
            }
        }
        hits
    }
}

/// Diagnostic scan: inspect the calling thread's TLSCache and pool for
/// pointers in [lo, hi).
pub fn audit_current_thread_cache(lo: *const c_void, hi: *const c_void) -> usize {
    unsafe {
        let mut hits = TlsCache::audit_pointers(tls(), lo, hi);
        // The cross-thread recycling pool: retired TLSCache objects. A pool
        // slot pointing into the audited range means a recycled cache was
        // corrupted. Snapshot the slots under the pool lock.
        CACHE_POOL.lock.acquire();
        let n = CACHE_POOL.count.load(Ordering::Relaxed).min(CACHE_POOL_CAP);
        let mut snapshot = [core::ptr::null_mut(); CACHE_POOL_CAP];
        for i in 0..n {
            snapshot[i] = (*CACHE_POOL.slots.get())[i];
        }
        CACHE_POOL.lock.release();
        // Report outside the lock: the audit prints to stderr, and holding
        // the pool spinlock across I/O would serialize thread churn against
        // it.
        for i in 0..n {
            let c = snapshot[i];
            if (c as usize) >= (lo as usize) && (c as usize) < (hi as usize) {
                use std::io::Write;
                let _ = writeln!(
                    std::io::stderr(),
                    "[fastalloc-audit] cache pool slot {} = {:p} -> IN RANGE",
                    i,
                    c
                );
                hits += 1;
            }
        }
        hits
    }
}
