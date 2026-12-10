//! Port of `src/global_heap.h` + `src/global_heap.cpp`.
//!
//! The global heap: 16 arenas of per-class slab lists plus lock-free MPSC
//! pending-return queues, and the bounded page-span cache
//! (`fast_alloc_purge()` drops it on demand).

#![allow(dead_code)]

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{
    AtomicBool, AtomicI32, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};

#[allow(unused_imports)] // debug_pat is used only under `debug-mode`
use crate::config::{
    class_index_to_size, debug_pat, is_plausible_heap_ptr, size_to_class_index, NUM_SIZE_CLASSES,
};
use crate::debug_aid::stats;
use crate::os_memory;
#[allow(unused_imports)] // names_no_slab is used only under `debug-mode`
use crate::slab::{block_slab_problem, names_no_slab, FreeBlock, Slab, NUM_ARENAS};
use crate::tls_cache::report_wild_freelist_link;

// ===========================================================================
// Spinlock with exponential backoff (port of ScopedSpinLock / AcquireBinLock)
// ===========================================================================
pub struct SpinLock {
    flag: AtomicBool,
}
unsafe impl Sync for SpinLock {}

impl SpinLock {
    pub const fn new() -> Self {
        SpinLock {
            flag: AtomicBool::new(false),
        }
    }
    pub fn acquire(&self) {
        let mut spins = 0u32;
        while self
            .flag
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            spins += 1;
            if spins > 64 {
                std::thread::yield_now();
                spins = 0;
            } else {
                core::hint::spin_loop(); // FAST_CPU_PAUSE: pause/yield instruction
            }
        }
    }
    pub fn release(&self) {
        self.flag.store(false, Ordering::Release);
    }
    /// test_and_set semantics: true when the lock was acquired.
    pub fn try_acquire(&self) -> bool {
        !self.flag.swap(true, Ordering::Acquire)
    }
}

pub struct SpinGuard<'a>(&'a SpinLock);
impl<'a> SpinGuard<'a> {
    pub fn new(lock: &'a SpinLock) -> Self {
        lock.acquire();
        SpinGuard(lock)
    }
}
impl Drop for SpinGuard<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

// ===========================================================================
// Page-span cache
//
// Caching policy:
//   - per-bin retention cap        : PAGE_CACHE_PER_BIN_BYTES (2 MB default)
//   - global retention high-water  : PAGE_CACHE_TOTAL_BYTES (64 MB default,
//                                    overridable via FASTALLOC_PAGE_CACHE_MB)
//   - blocks that do not fit are returned to the OS immediately
//   - purge_page_cache() can drop the whole cache on demand
//   - every insert/remove maintains the global byte counter so the cap is
//     enforced across bins, not just within one bin
// ===========================================================================
pub const MAX_CACHED_PAGES: usize = 512; // up to 2MB spans
const PAGE_CACHE_PER_BIN_BYTES: usize = 2 * 1024 * 1024;

fn page_cache_total_limit() -> usize {
    use crate::page_cache_limit::page_cache_limit_bytes;
    static LIMIT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        page_cache_limit_bytes(std::env::var("FASTALLOC_PAGE_CACHE_MB").ok().as_deref(), 64)
    })
}

#[repr(C)]
struct PageNode {
    next: *mut PageNode,
}

struct PageBin {
    lock: SpinLock,
    head: UnsafeCell<*mut PageNode>, // guarded by 'lock'
    count: UnsafeCell<usize>,        // guarded by 'lock'
}
unsafe impl Sync for PageBin {}

static PAGE_BINS: [PageBin; MAX_CACHED_PAGES + 1] = [const {
    PageBin {
        lock: SpinLock::new(),
        head: UnsafeCell::new(core::ptr::null_mut()),
        count: UnsafeCell::new(0),
    }
}; MAX_CACHED_PAGES + 1];

// Lock-free "bin non-empty" hints (9 words x 64 bins). Written only under
// the owning bin's lock with atomic RMWs; read without any lock during the
// best-fit scan. A stale SET hint is harmless (the pop re-verifies under
// the bin lock); a stale CLEAR hint only costs a fallback mmap.
static PAGE_NONEMPTY: [AtomicU64; (MAX_CACHED_PAGES + 64) / 64] =
    [const { AtomicU64::new(0) }; (MAX_CACHED_PAGES + 64) / 64];
const _: () = assert!(
    (MAX_CACHED_PAGES + 1).div_ceil(64) <= (MAX_CACHED_PAGES + 64) / 64,
    "PAGE_NONEMPTY must cover every bit index through MAX_CACHED_PAGES + 1"
);

#[inline]
fn mark_non_empty(pages: usize) {
    PAGE_NONEMPTY[pages >> 6].fetch_or(1u64 << (pages & 63), Ordering::Relaxed);
}
#[inline]
fn mark_maybe_empty(pages: usize) {
    PAGE_NONEMPTY[pages >> 6].fetch_and(!(1u64 << (pages & 63)), Ordering::Relaxed);
}
// Smallest hinted bin index > 'pages', or 0 if none (index 0 is unused).
#[inline]
fn first_non_empty_above(pages: usize) -> usize {
    if pages >= MAX_CACHED_PAGES {
        return 0;
    }
    let need = pages + 1;
    let mut w = need >> 6;
    let mut word = PAGE_NONEMPTY[w].load(Ordering::Relaxed) & (!0u64 << (need & 63));
    if word == 0 {
        let words = PAGE_NONEMPTY.len();
        w += 1;
        while w < words {
            word = PAGE_NONEMPTY[w].load(Ordering::Relaxed);
            if word != 0 {
                break;
            }
            w += 1;
        }
    }
    if word == 0 {
        return 0;
    }
    let p = (w << 6) + word.trailing_zeros() as usize;
    if p <= MAX_CACHED_PAGES && p > pages {
        p
    } else {
        0
    }
}

static PAGE_CACHE_TOTAL_BYTES: AtomicUsize = AtomicUsize::new(0);

// Test seam for OOM simulation (unit tests set this from the test binary).
// Plain atomic: only consulted on the slow path.
static G_OOM_FAIL_COUNTDOWN: AtomicI32 = AtomicI32::new(0);

fn bin_retention_count(span_pages: usize) -> usize {
    let span_size = span_pages * os_memory::page_size();
    let by_size = PAGE_CACHE_PER_BIN_BYTES / span_size;
    // The floor is 1 so that a span larger than half the per-bin budget (the
    // 2 MB spans of bin[MAX_CACHED_PAGES]) never parks two of them. The
    // ceiling is 64 entries.
    by_size.clamp(1, 64)
}

fn page_heap_allocate(size: usize) -> *mut u8 {
    let page_size = os_memory::page_size();
    #[cfg(feature = "debug-mode")]
    crate::os_memory::debug_assert_page_aligned("PageHeapAllocate: size is not page-aligned", size);

    let pages = size / page_size;
    if pages <= MAX_CACHED_PAGES && pages > 0 {
        // 1) Exact-size bin (common, cheapest).
        {
            let bin = &PAGE_BINS[pages];
            bin.lock.acquire();
            unsafe {
                let head = *bin.head.get();
                if !head.is_null() {
                    let node = head;
                    *bin.head.get() = (*node).next;
                    *bin.count.get() -= 1;
                    if (*bin.head.get()).is_null() {
                        mark_maybe_empty(pages);
                    }
                    bin.lock.release();
                    PAGE_CACHE_TOTAL_BYTES.fetch_sub(size, Ordering::Relaxed);
                    stats::count_page_cache_hit();
                    // The popped span leaves the cache: keep the public
                    // parked-bytes stat in step with the internal retention
                    // counter (every store->hit cycle must be net zero).
                    stats::count_page_cache_remove(size);
                    // Scrub the span-base header region: the span retains
                    // stale metadata from its previous life (PageNode/Slab/
                    // LargeAllocHeader/FreeBlock); 256 B covers every header
                    // type the base region can carry.
                    core::ptr::write_bytes(node.cast::<u8>(), 0, 256);
                    return node.cast::<u8>();
                }
            }
            bin.lock.release();
        }

        // 2) Best-fit split: no span of the requested size is cached while
        //    a larger one is. Take the smallest cached span >= the request,
        //    use its head, and park the tail pages in the exact-size bin
        //    for the next caller. Lock order is always high bin -> low bin,
        //    so concurrent splits cannot deadlock.
        let mut p = first_non_empty_above(pages);
        while p != 0 {
            let bin = &PAGE_BINS[p];
            bin.lock.acquire();
            unsafe {
                let head = *bin.head.get();
                if !head.is_null() {
                    let node = head;
                    *bin.head.get() = (*node).next;
                    *bin.count.get() -= 1;
                    if (*bin.head.get()).is_null() {
                        mark_maybe_empty(p);
                    }
                    let span_bytes = p * page_size;
                    PAGE_CACHE_TOTAL_BYTES.fetch_sub(span_bytes, Ordering::Relaxed);
                    // The full popped span leaves the cache (the split tail
                    // re-parks below and re-adds its bytes).
                    stats::count_page_cache_remove(span_bytes);

                    let rem_pages = p - pages;
                    if rem_pages > 0 {
                        // Split tail: park it in the exact-size bin ONLY if
                        // the per-bin cap has room. Lock order is strictly
                        // high bin -> low bin (rem_pages < p).
                        let rbin = &PAGE_BINS[rem_pages];
                        let mut parked = false;
                        rbin.lock.acquire();
                        if *rbin.count.get() < bin_retention_count(rem_pages) {
                            let rem = node.cast::<u8>().add(size) as *mut PageNode;
                            (*rem).next = *rbin.head.get();
                            *rbin.head.get() = rem;
                            *rbin.count.get() += 1;
                            mark_non_empty(rem_pages);
                            parked = true;
                            // Account the tail's bytes while the bin lock is
                            // held: a concurrent exact-size pop of this tail
                            // must not fetch_sub() before our fetch_add()
                            // lands, or the global counter transiently wraps
                            // near SIZE_MAX and PageHeapFree's cap admission
                            // makes garbage decisions.
                            PAGE_CACHE_TOTAL_BYTES
                                .fetch_add(rem_pages * page_size, Ordering::Relaxed);
                            stats::count_page_cache_store(rem_pages * page_size);
                        }
                        rbin.lock.release();
                        if !parked {
                            // Retention cap full: the tail never parks, so it
                            // owes no bytes - release the pages to the OS.
                            os_memory::free_pages(
                                node.cast::<u8>().add(size),
                                rem_pages * page_size,
                            );
                            stats::count_page_cache_bypass();
                        }
                    }
                    bin.lock.release();
                    stats::count_page_cache_hit();
                    // Same span-base scrub as the exact-bin path above.
                    core::ptr::write_bytes(node.cast::<u8>(), 0, 256);
                    return node.cast::<u8>();
                }
            }
            mark_maybe_empty(p); // stale hint
            bin.lock.release();
            p = first_non_empty_above(p);
        }
    }
    os_memory::allocate_pages(size)
}

fn page_heap_free(ptr: *mut u8, size: usize) {
    let page_size = os_memory::page_size();
    #[cfg(feature = "debug-mode")]
    crate::os_memory::debug_assert_page_aligned("PageHeapFree: size is not page-aligned", size);

    let pages = size / page_size;
    if pages <= MAX_CACHED_PAGES && pages > 0 {
        let bin = &PAGE_BINS[pages];
        // Global high-water mark: never let the whole cache exceed the cap
        // because of this insertion. Admission must decide against the
        // counter's actual value: a fetch_add-then-roll-back scheme lets
        // concurrent inserters each observe total <= limit from their own
        // post-add snapshot and collectively overshoot the cap (bounded by
        // threads x span), and its rollback window publishes inflated totals
        // to every concurrent admission check. CAS admission avoids both.
        let mut total = PAGE_CACHE_TOTAL_BYTES.load(Ordering::Relaxed);
        let mut admitted = false;
        while total + size <= page_cache_total_limit() {
            match PAGE_CACHE_TOTAL_BYTES.compare_exchange_weak(
                total,
                total + size,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    admitted = true;
                    break;
                }
                Err(cur) => total = cur,
            }
        }
        if admitted {
            bin.lock.acquire();
            unsafe {
                if *bin.count.get() < bin_retention_count(pages) {
                    let node = ptr as *mut PageNode;
                    (*node).next = *bin.head.get();
                    *bin.head.get() = node;
                    *bin.count.get() += 1;
                    mark_non_empty(pages);
                    bin.lock.release();
                    stats::count_page_cache_store(size);
                    return;
                }
            }
            bin.lock.release();
            // Retention cap full: undo the admission.
            PAGE_CACHE_TOTAL_BYTES.fetch_sub(size, Ordering::Relaxed);
        }
        // This span never parked any bytes (either the global cap rejected
        // it or the per-bin retention cap was full), so only the eviction
        // counter moves - never subtract bytes that were never stored.
        stats::count_page_cache_bypass();
    }
    os_memory::free_pages(ptr, size);
}

fn purge_page_cache_locked() -> usize {
    let mut released = 0usize;
    let page_size = os_memory::page_size();
    for p in 1..=MAX_CACHED_PAGES {
        let bin = &PAGE_BINS[p];
        bin.lock.acquire();
        unsafe {
            let mut node = *bin.head.get();
            *bin.head.get() = core::ptr::null_mut();
            let detached = *bin.count.get();
            *bin.count.get() = 0;
            mark_maybe_empty(p);
            // Account the detached spans while the bin lock is still held,
            // so concurrent page_heap_free admission decisions never count
            // already-detached spans as retained budget. The unmap itself
            // stays outside the bin lock.
            if detached > 0 {
                PAGE_CACHE_TOTAL_BYTES.fetch_sub(detached * p * page_size, Ordering::Relaxed);
            }
            bin.lock.release();
            while !node.is_null() {
                let next = (*node).next;
                let span_size = p * page_size;
                os_memory::free_pages(node.cast::<u8>(), span_size);
                stats::count_page_cache_evict(span_size);
                released += span_size;
                node = next;
            }
        }
    }
    released
}

// ---------------------------------------------------------------------------
// Freelist link / slab pointer validation (port of the anonymous-namespace
// helpers of global_heap.cpp)
// ---------------------------------------------------------------------------
// Freelist link validation: validates a link before dereferencing. A link
// that fails the plausibility check is treated as the end of the list and
// dropped to prevent corrupt traversals.
#[inline]
unsafe fn walk_link_plausible(node: *mut FreeBlock, where_: &str, class_index: usize) -> bool {
    if node.is_null() {
        return true; // list end: fine
    }
    if is_plausible_heap_ptr(node.cast()) {
        return true;
    }
    report_wild_freelist_link(where_, class_index, node as usize);
    false
}

// Slab pointer validation: a block is returned through the slab its header
// names, so that header has to describe the block as one of its own. Outside
// debug builds a block that fails is dropped, with a report; debug builds
// stop with a violation.
#[inline]
unsafe fn block_slab_usable(node: *mut FreeBlock, where_: &str) -> bool {
    match block_slab_problem(node, NUM_ARENAS as u32) {
        None => true,
        Some(problem) => {
            #[cfg(feature = "debug-mode")]
            {
                let site = format!(
                    "{}: block {:p} names {:p} as its slab, but {}",
                    where_,
                    node,
                    (*node).slab,
                    problem
                );
                let mut info = crate::debug_aid::ViolationInfo::new(if names_no_slab(node) {
                    crate::debug_aid::Violation::BadSlabMagic
                } else {
                    crate::debug_aid::Violation::BadBlockHeader
                });
                info.ptr = node.cast();
                info.where_ = site;
                crate::debug_aid::report_violation(info);
            }
            #[cfg(not(feature = "debug-mode"))]
            {
                crate::slab::report_foreign_slab(where_, node.cast(), (*node).slab.cast(), problem);
                false
            }
        }
    }
}

// ===========================================================================
// GlobalHeap
// ===========================================================================
// The instance uses const-initialized static storage and is intentionally
// never destroyed. This avoids destruction-order issues with late
// thread-local destructors and removes heap allocations during bootstrap.
pub struct GlobalHeap {
    next_arena: AtomicU32,
    shutting_down: AtomicBool,
    arenas: [Arena; NUM_ARENAS],
}

// Lock-free pending return queue per size class
#[repr(C, align(64))]
pub struct PendingList {
    pub head: AtomicPtr<FreeBlock>,
    _pad: [u8; 56],
}
const _: () = assert!(core::mem::size_of::<PendingList>() == 64);

pub struct Arena {
    class_locks: [SpinLock; NUM_SIZE_CLASSES],
    partial_slabs: [AtomicPtr<Slab>; NUM_SIZE_CLASSES],
    full_slabs: [AtomicPtr<Slab>; NUM_SIZE_CLASSES],
    pending_returns: [PendingList; NUM_SIZE_CLASSES],
}
unsafe impl Sync for Arena {}

impl Arena {
    // `EMPTY` is a const template (evaluated at each use site), not a
    // shared constant: clippy's interior-mutability lint does not apply.
    #[allow(clippy::declare_interior_mutable_const)]
    const EMPTY: Arena = Arena {
        class_locks: [const { SpinLock::new() }; NUM_SIZE_CLASSES],
        partial_slabs: [const { AtomicPtr::new(core::ptr::null_mut()) }; NUM_SIZE_CLASSES],
        full_slabs: [const { AtomicPtr::new(core::ptr::null_mut()) }; NUM_SIZE_CLASSES],
        pending_returns: [const {
            PendingList {
                head: AtomicPtr::new(core::ptr::null_mut()),
                _pad: [0; 56],
            }
        }; NUM_SIZE_CLASSES],
    };
}

pub static GLOBAL_HEAP: GlobalHeap = GlobalHeap {
    next_arena: AtomicU32::new(0),
    shutting_down: AtomicBool::new(false),
    arenas: [const { Arena::EMPTY }; NUM_ARENAS],
};

extern "C" fn on_process_exit() {
    GLOBAL_HEAP.shutting_down.store(true, Ordering::Release);
}

static INIT_ONCE: std::sync::OnceLock<()> = std::sync::OnceLock::new();

#[inline]
pub fn instance() -> &'static GlobalHeap {
    INIT_ONCE.get_or_init(|| {
        // Mark shutdown at process exit so TLSCache destructors skip
        // reflushing memory into the global heap.
        unsafe {
            libc::atexit(on_process_exit);
        }
    });
    &GLOBAL_HEAP
}

fn should_fail_allocation_for_test() -> bool {
    let mut left = G_OOM_FAIL_COUNTDOWN.load(Ordering::Relaxed);
    while left > 0 {
        match G_OOM_FAIL_COUNTDOWN.compare_exchange_weak(
            left,
            left - 1,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return true,
            Err(cur) => left = cur,
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Test hooks (mirror of the C++ tests/test_hooks.h; compiled into every
// build, zero cost unless a test calls them).
// ---------------------------------------------------------------------------
pub fn fastalloc_test_set_oom_countdown(n: i32) {
    G_OOM_FAIL_COUNTDOWN.store(n, Ordering::Relaxed);
}
pub fn fastalloc_test_get_oom_countdown() -> i32 {
    G_OOM_FAIL_COUNTDOWN.load(Ordering::Relaxed)
}
pub fn fastalloc_test_page_cache_bytes() -> usize {
    PAGE_CACHE_TOTAL_BYTES.load(Ordering::Relaxed)
}
pub fn fastalloc_test_purge_page_cache() -> usize {
    instance().purge_page_cache()
}
pub fn fastalloc_test_kept_pages() -> usize {
    os_memory::kept_header_pages()
}
pub fn fastalloc_test_kept_page_limit() -> usize {
    os_memory::kept_page_limit()
}

// ---------------------------------------------------------------------------
// Intrusive slab list helpers (written under the class lock)
// ---------------------------------------------------------------------------
unsafe fn push_slab(head: &AtomicPtr<Slab>, slab: *mut Slab) {
    let head_ptr = head.load(Ordering::Relaxed);
    (*slab).next = head_ptr;
    (*slab).prev = core::ptr::null_mut();
    if !head_ptr.is_null() {
        (*head_ptr).prev = slab;
    }
    head.store(slab, Ordering::Relaxed);
}

unsafe fn remove_slab(head: &AtomicPtr<Slab>, slab: *mut Slab) {
    if !(*slab).prev.is_null() {
        (*(*slab).prev).next = (*slab).next;
    } else {
        head.store((*slab).next, Ordering::Relaxed);
    }
    if !(*slab).next.is_null() {
        (*(*slab).next).prev = (*slab).prev;
    }
    (*slab).next = core::ptr::null_mut();
    (*slab).prev = core::ptr::null_mut();
}

impl GlobalHeap {
    pub fn get_next_arena(&self) -> u32 {
        self.next_arena.fetch_add(1, Ordering::Relaxed) % NUM_ARENAS as u32
    }

    /// True once process shutdown has begun. Thread-cache destructors check
    /// this and skip reflushing memory back into the global heap, avoiding
    /// destruction-order conflicts with late TLS callbacks.
    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    unsafe fn allocate_new_slab(&self, class_index: usize, arena_index: u32) -> *mut Slab {
        let block_size = class_index_to_size(class_index);
        let mut target_blocks = 256usize;
        if block_size >= 1024 {
            target_blocks = 128;
        }
        if block_size >= 4096 {
            target_blocks = 32;
        }

        let mut target_size = block_size * target_blocks;
        if target_size < 65536 {
            target_size = 65536;
        }
        if target_size > 2 * 1024 * 1024 {
            target_size = 2 * 1024 * 1024;
        }

        let page_size = os_memory::page_size();
        let memory_size = (target_size + page_size - 1) & !(page_size - 1);

        // OOM injection seam (tests only; zero cost otherwise: one relaxed load).
        if should_fail_allocation_for_test() {
            return core::ptr::null_mut();
        }

        let memory = page_heap_allocate(memory_size);
        if memory.is_null() {
            return core::ptr::null_mut();
        }

        stats::count_os_alloc(memory_size);

        let slab = Slab::create(
            memory.cast::<c_void>(),
            memory_size,
            block_size,
            arena_index,
        );
        if slab.is_null() {
            // Slab::create rejected the geometry (should not happen with our
            // call sites, but be robust): give the span back.
            page_heap_free(memory, memory_size);
            stats::count_os_free(memory_size);
            return core::ptr::null_mut();
        }
        #[cfg(feature = "logging")]
        if crate::debug_aid::log_enabled(crate::debug_aid::LogLevel::Debug) {
            crate::debug_aid::log_event(
                crate::debug_aid::LogLevel::Debug,
                "slab-create",
                format!(
                    "slab={:p} size={} class={} arena={}",
                    slab, memory_size, class_index, arena_index
                ),
            );
        }
        slab
    }

    /// Process a popped single-arena single-class pending list into its
    /// slabs. Returns memory, moves full->partial, frees empty slabs.
    unsafe fn process_pending_list_locked(
        &self,
        arena_index: u32,
        class_index: usize,
        mut pending: *mut FreeBlock,
    ) {
        if pending.is_null() {
            return;
        }
        let arena = &self.arenas[arena_index as usize];
        while !pending.is_null() {
            // A link that cannot be read ends the list here: nothing behind
            // it is reachable. A block whose header cannot be trusted is
            // dropped on its own; the blocks behind it are not implicated.
            if !walk_link_plausible(pending, "ProcessPendingList", class_index) {
                return;
            }
            let mut next = (*pending).next;
            if !walk_link_plausible(next, "ProcessPendingList(next)", class_index) {
                next = core::ptr::null_mut();
            }
            if !block_slab_usable(pending, "ProcessPendingList(slab)") {
                pending = next;
                continue;
            }
            let slab = (*pending).slab;

            let was_full = (*slab).is_full();
            (*slab).deallocate(pending.cast());

            if was_full {
                remove_slab(&arena.full_slabs[class_index], slab);
                push_slab(&arena.partial_slabs[class_index], slab);
            }

            if (*slab).is_empty() {
                remove_slab(&arena.partial_slabs[class_index], slab);
                let freed_size = (*slab).memory_size; // capture BEFORE unmap
                page_heap_free(slab.cast::<u8>(), freed_size);
                stats::count_os_free(freed_size);
            }
            pending = next;
        }
    }

    unsafe fn drain_pending_returns(&self, arena_index: u32, class_index: usize) {
        let arena = &self.arenas[arena_index as usize];
        if arena.pending_returns[class_index]
            .head
            .load(Ordering::Relaxed)
            .is_null()
        {
            return;
        }
        let pending = arena.pending_returns[class_index]
            .head
            .swap(core::ptr::null_mut(), Ordering::Acquire);
        if pending.is_null() {
            return;
        }
        self.process_pending_list_locked(arena_index, class_index, pending);
    }

    /// Fetch a block from a specific size class. No call site: thread caches
    /// refill through allocate_batch.
    pub unsafe fn allocate_block(&self, class_index: usize, arena_index: u32) -> *mut FreeBlock {
        let arena = &self.arenas[arena_index as usize];
        let mut ptr: *mut FreeBlock = core::ptr::null_mut();
        {
            let _lock = SpinGuard::new(&arena.class_locks[class_index]);
            self.drain_pending_returns(arena_index, class_index);

            let slab = arena.partial_slabs[class_index].load(Ordering::Relaxed);
            if !slab.is_null() {
                ptr = (*slab).allocate();
                if (*slab).is_full() {
                    remove_slab(&arena.partial_slabs[class_index], slab);
                    push_slab(&arena.full_slabs[class_index], slab);
                }
            } else {
                let new_slab = self.allocate_new_slab(class_index, arena_index);
                if !new_slab.is_null() {
                    push_slab(&arena.partial_slabs[class_index], new_slab);
                    ptr = (*new_slab).allocate();
                    if (*new_slab).is_full() {
                        remove_slab(&arena.partial_slabs[class_index], new_slab);
                        push_slab(&arena.full_slabs[class_index], new_slab);
                    }
                }
            }
        }
        ptr
    }

    unsafe fn extract_blocks_from_slab(
        &self,
        slab: *mut Slab,
        class_index: usize,
        target_count: usize,
        actual_count: &mut usize,
        arena_index: u32,
    ) -> *mut FreeBlock {
        let mut head: *mut FreeBlock = core::ptr::null_mut();
        let mut tail: *mut FreeBlock = core::ptr::null_mut();

        while *actual_count < target_count && !(*slab).is_full() {
            let block = (*slab).allocate();
            if block.is_null() || !is_plausible_heap_ptr(block.cast()) {
                // Stop extraction if the slab returns null or an implausible
                // address, returning only valid extracted blocks.
                if !block.is_null() {
                    report_wild_freelist_link("ExtractBlocksFromSlab", class_index, block as usize);
                }
                break;
            }
            if head.is_null() {
                head = block;
                tail = block;
            } else {
                (*tail).next = block;
                tail = block;
            }
            *actual_count += 1;
        }

        let arena = &self.arenas[arena_index as usize];
        if (*slab).is_full() {
            remove_slab(&arena.partial_slabs[class_index], slab);
            push_slab(&arena.full_slabs[class_index], slab);
        }

        if !tail.is_null() {
            (*tail).next = core::ptr::null_mut();
        }
        head
    }

    pub unsafe fn allocate_batch(
        &self,
        class_index: usize,
        target_count: usize,
        actual_count: &mut usize,
        arena_index: u32,
    ) -> *mut FreeBlock {
        *actual_count = 0;
        let arena = &self.arenas[arena_index as usize];
        let mut result: *mut FreeBlock = core::ptr::null_mut();

        const K_FEED_MAX_LIST: usize = 64; // bounded pending-walk threshold

        {
            let _lock = SpinGuard::new(&arena.class_locks[class_index]);

            // ------------------------------------------------------------------
            // 1) Direct-feed from this arena's pending queue.
            //
            // Blocks parked in pending (thread-exit defers / contended
            // flushes) are already free, single-class, single-arena: feed
            // them straight to the caller with zero slab work. Short
            // remainders are re-parked (bounded walk); OVER-LONG remainders
            // are drained into the slabs instead, which (a) keeps every
            // pending queue O(64) and (b) puts recently-faulted WARM blocks
            // back on the slab free list, so the extraction path below stops
            // carving virgin (page-faulting) space.
            // ------------------------------------------------------------------
            let pl = &arena.pending_returns[class_index];
            let mut pending = pl.head.swap(core::ptr::null_mut(), Ordering::Acquire);
            if !pending.is_null() && !is_plausible_heap_ptr(pending.cast()) {
                report_wild_freelist_link(
                    "AllocateBatch(pending head)",
                    class_index,
                    pending as usize,
                );
                pending = core::ptr::null_mut();
            }
            if !pending.is_null() {
                let mut split = pending;
                let mut taken = 1usize;
                while taken < target_count && !(*split).next.is_null() {
                    let nxt = (*split).next;
                    if !is_plausible_heap_ptr(nxt.cast()) {
                        report_wild_freelist_link(
                            "AllocateBatch(feed walk)",
                            class_index,
                            nxt as usize,
                        );
                        break;
                    }
                    split = nxt;
                    taken += 1;
                }
                let mut rest_head = (*split).next;
                if !rest_head.is_null() && !is_plausible_heap_ptr(rest_head.cast()) {
                    rest_head = core::ptr::null_mut(); // wild tail: cut, drop the rest
                }
                (*split).next = core::ptr::null_mut();
                result = pending;
                *actual_count = taken;
                if !rest_head.is_null() {
                    // Measure the remainder with a hard cap.
                    let mut tail = rest_head;
                    let mut len = 1usize;
                    while !(*tail).next.is_null() && len < K_FEED_MAX_LIST {
                        let nxt = (*tail).next;
                        if !is_plausible_heap_ptr(nxt.cast()) {
                            report_wild_freelist_link(
                                "AllocateBatch(remainder walk)",
                                class_index,
                                nxt as usize,
                            );
                            break;
                        }
                        tail = nxt;
                        len += 1;
                    }
                    if (*tail).next.is_null() {
                        // Short: re-park via the lock-free CAS protocol.
                        let mut old_head = pl.head.load(Ordering::Relaxed);
                        loop {
                            (*tail).next = old_head;
                            match pl.head.compare_exchange_weak(
                                old_head,
                                rest_head,
                                Ordering::Release,
                                Ordering::Relaxed,
                            ) {
                                Ok(_) => break,
                                Err(cur) => old_head = cur,
                            }
                        }
                    } else {
                        // Over-long: drain into the slabs (warm free lists).
                        self.process_pending_list_locked(arena_index, class_index, rest_head);
                    }
                }
            }

            // ------------------------------------------------------------------
            // 2) Cross-arena steal. Arena assignment rotates round-robin, so
            // the next owner of arena A appears 16 spawns later; with random
            // class sets the LOCAL pending queue for a class is often empty
            // while another arena holds a stock of freed blocks for it. A
            // single try-lock per foreign arena cannot deadlock (never
            // retried while holding A).
            // ------------------------------------------------------------------
            if *actual_count < target_count {
                let mut off = 1u32;
                while off < NUM_ARENAS as u32 && *actual_count < target_count {
                    let a2 = (arena_index + off) % NUM_ARENAS as u32;
                    let lk = &self.arenas[a2 as usize].class_locks[class_index];
                    if !lk.try_acquire() {
                        off += 1;
                        continue; // busy: skip
                    }
                    let pl2 = &self.arenas[a2 as usize].pending_returns[class_index];
                    let mut p2 = pl2.head.swap(core::ptr::null_mut(), Ordering::Acquire);
                    if !p2.is_null() && !is_plausible_heap_ptr(p2.cast()) {
                        report_wild_freelist_link(
                            "AllocateBatch(steal head)",
                            class_index,
                            p2 as usize,
                        );
                        p2 = core::ptr::null_mut();
                    }
                    if !p2.is_null() {
                        let mut split2 = p2;
                        let mut taken2 = 1usize;
                        while *actual_count + taken2 < target_count && !(*split2).next.is_null() {
                            let nxt2 = (*split2).next;
                            if !is_plausible_heap_ptr(nxt2.cast()) {
                                report_wild_freelist_link(
                                    "AllocateBatch(steal walk)",
                                    class_index,
                                    nxt2 as usize,
                                );
                                break;
                            }
                            split2 = nxt2;
                            taken2 += 1;
                        }
                        let mut rest2 = (*split2).next;
                        if !rest2.is_null() && !is_plausible_heap_ptr(rest2.cast()) {
                            rest2 = core::ptr::null_mut(); // wild tail: cut, drop
                        }
                        (*split2).next = core::ptr::null_mut();
                        // Append the stolen batch to the result (result is short).
                        if result.is_null() {
                            result = p2;
                            *actual_count = taken2;
                        } else {
                            let mut tailr = result;
                            while !(*tailr).next.is_null() {
                                let nxt = (*tailr).next;
                                if !is_plausible_heap_ptr(nxt.cast()) {
                                    report_wild_freelist_link(
                                        "AllocateBatch(append walk)",
                                        class_index,
                                        nxt as usize,
                                    );
                                    break;
                                }
                                tailr = nxt;
                            }
                            // If the append walk stopped on an invalid link,
                            // cut the result there and append after the cut.
                            (*tailr).next = p2;
                            *actual_count += taken2;
                        }
                        if !rest2.is_null() {
                            self.process_pending_list_locked(a2, class_index, rest2);
                        }
                    }
                    lk.release();
                    off += 1;
                }
            }

            // ------------------------------------------------------------------
            // 3) Slab extraction: warm freelist blocks first (returned by
            // the drain above), virgin carving only as the last resort.
            //
            // Partial slabs are tried in turn: one whose free list could not
            // be trusted yields nothing (see Slab::allocate) and must not turn
            // this refill into a failure while other slabs, or virgin
            // memory, are available. A slab that stays at the head of the
            // list without yielding ends the pass: trying it again cannot end
            // differently.
            // ------------------------------------------------------------------
            if result.is_null() {
                while result.is_null() {
                    let slab = arena.partial_slabs[class_index].load(Ordering::Relaxed);
                    if slab.is_null() {
                        break;
                    }
                    result = self.extract_blocks_from_slab(
                        slab,
                        class_index,
                        target_count,
                        actual_count,
                        arena_index,
                    );
                    if result.is_null()
                        && arena.partial_slabs[class_index].load(Ordering::Relaxed) == slab
                    {
                        break;
                    }
                }
                if result.is_null() {
                    let new_slab = self.allocate_new_slab(class_index, arena_index);
                    if !new_slab.is_null() {
                        push_slab(&arena.partial_slabs[class_index], new_slab);
                        result = self.extract_blocks_from_slab(
                            new_slab,
                            class_index,
                            target_count,
                            actual_count,
                            arena_index,
                        );
                    }
                }
            }
        }

        result
    }

    /// Return a block directly to its slab. No call site: blocks go back
    /// through deallocate_batch_class or defer_bin_to_pending.
    pub unsafe fn deallocate_block_slab(&self, slab: *mut Slab, ptr: *mut c_void) {
        let _ = slab;
        let block = ptr as *mut FreeBlock;
        if !is_plausible_heap_ptr(block.cast())
            || !block_slab_usable(block, "GlobalHeap::deallocate_block_slab(slab)")
        {
            return;
        }
        (*block).next = core::ptr::null_mut();
        self.deallocate_batch_class((*block).class_index as usize, block);
    }

    unsafe fn split_list_by_arena(
        &self,
        mut head: *mut FreeBlock,
        heads: &mut [*mut FreeBlock; NUM_ARENAS],
        tails: &mut [*mut FreeBlock; NUM_ARENAS],
    ) {
        for i in 0..NUM_ARENAS {
            heads[i] = core::ptr::null_mut();
            tails[i] = core::ptr::null_mut();
        }
        while !head.is_null() {
            // A link that cannot be read ends the list here: nothing behind
            // it is reachable. A block whose header cannot be trusted is
            // dropped on its own; the blocks behind it are not implicated.
            if !walk_link_plausible(head, "SplitListByArena", 0) {
                return;
            }
            let mut next = (*head).next;
            if !walk_link_plausible(next, "SplitListByArena(next)", 0) {
                next = core::ptr::null_mut();
            }
            if !block_slab_usable(head, "SplitListByArena(slab)") {
                head = next;
                continue;
            }
            let arena_index = (*(*head).slab).arena_index as usize;
            if heads[arena_index].is_null() {
                heads[arena_index] = head;
                tails[arena_index] = head;
            } else {
                (*tails[arena_index]).next = head;
                tails[arena_index] = head;
            }
            (*head).next = core::ptr::null_mut();
            head = next;
        }
    }

    /// Lock-free deferred hand-off of a single-class bin list to the
    /// per-arena pending queues (thread-exit path). No class lock is taken
    /// and no per-block slab work happens here; the next thread that
    /// refills one of these (arena, class) pairs pays that cost via
    /// drain_pending_returns. Blocks are routed by their own slab's arena.
    pub unsafe fn defer_bin_to_pending(&self, class_index: usize, head: *mut FreeBlock) {
        if head.is_null() {
            return;
        }
        let mut heads = [core::ptr::null_mut(); NUM_ARENAS];
        let mut tails = [core::ptr::null_mut(); NUM_ARENAS];
        self.split_list_by_arena(head, &mut heads, &mut tails);

        for i in 0..NUM_ARENAS {
            let list = heads[i];
            if list.is_null() {
                continue;
            }
            let tail = tails[i];
            // Lock-free MPSC hand-off (same protocol as the contended path
            // of deallocate_batch_class).
            let pl = &self.arenas[i].pending_returns[class_index];
            let mut old_head = pl.head.load(Ordering::Relaxed);
            loop {
                (*tail).next = old_head;
                match pl.head.compare_exchange_weak(
                    old_head,
                    list,
                    Ordering::Release,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(cur) => old_head = cur,
                }
            }
            stats::count_pending_push();
        }
    }

    /// Single-class batch return (TLS overflow flush). The arena split is
    /// still per-block because a bin may hold blocks foreign to this
    /// thread's arena (cross-thread frees), but it uses a 16-entry table and
    /// the per-arena lists go through the lock-free pending queue when
    /// contended.
    pub unsafe fn deallocate_batch_class(&self, class_index: usize, head: *mut FreeBlock) {
        if head.is_null() {
            return;
        }
        let mut heads = [core::ptr::null_mut(); NUM_ARENAS];
        let mut tails = [core::ptr::null_mut(); NUM_ARENAS];
        self.split_list_by_arena(head, &mut heads, &mut tails);

        for i in 0..NUM_ARENAS {
            let list = heads[i];
            if list.is_null() {
                continue;
            }
            let arena = &self.arenas[i];
            if arena.class_locks[class_index].try_acquire() {
                self.process_batch_locked(i as u32, class_index, list);
                arena.class_locks[class_index].release();
            } else {
                // Contended: lock-free MPSC hand-off.
                let tail = tails[i];
                let pl = &arena.pending_returns[class_index];
                let mut old_head = pl.head.load(Ordering::Relaxed);
                loop {
                    (*tail).next = old_head;
                    match pl.head.compare_exchange_weak(
                        old_head,
                        list,
                        Ordering::Release,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => break,
                        Err(cur) => old_head = cur,
                    }
                }
                stats::count_pending_push();
            }
        }
    }

    /// Shared logic of the two deallocation paths (locked processing of a
    /// single-class, single-arena list).
    unsafe fn process_batch_locked(
        &self,
        arena_index: u32,
        class_index: usize,
        mut curr: *mut FreeBlock,
    ) {
        let arena = &self.arenas[arena_index as usize];
        while !curr.is_null() {
            if !walk_link_plausible(curr, "ProcessBatchLocked", class_index) {
                return;
            }
            let mut next = (*curr).next;
            if !walk_link_plausible(next, "ProcessBatchLocked(next)", class_index) {
                next = core::ptr::null_mut();
            }
            if !block_slab_usable(curr, "ProcessBatchLocked(slab)") {
                curr = next;
                continue;
            }
            let slab = (*curr).slab;
            let was_full = (*slab).is_full();
            (*slab).deallocate(curr.cast());

            if was_full {
                remove_slab(&arena.full_slabs[class_index], slab);
                push_slab(&arena.partial_slabs[class_index], slab);
            }

            if (*slab).is_empty() {
                remove_slab(&arena.partial_slabs[class_index], slab);
                let freed_size = (*slab).memory_size; // capture BEFORE unmap
                page_heap_free(slab.cast::<u8>(), freed_size);
                stats::count_os_free(freed_size);
            }
            curr = next;
        }
        self.drain_pending_returns(arena_index, class_index);
    }

    /// The incoming list is split by (arena, class) using each block's own
    /// slab metadata.
    #[allow(unused_assignments)]
    // the C++ carries the same dead store on break Routing tables are stack-resident. No call site: the
    /// thread cache uses the single-class variant (kept for parity with the
    /// C++ API).
    pub unsafe fn deallocate_batch(&self, head: *mut FreeBlock) {
        if head.is_null() {
            return;
        }

        // Phase 1: split into per-arena lists (stack tables, no allocation).
        let mut arena_heads: [*mut FreeBlock; NUM_ARENAS] = [core::ptr::null_mut(); NUM_ARENAS];
        let mut arena_tails: [*mut FreeBlock; NUM_ARENAS] = [core::ptr::null_mut(); NUM_ARENAS];

        let mut head = head;
        while !head.is_null() {
            if !walk_link_plausible(head, "DeallocateBatch", 0)
                || !block_slab_usable(head, "DeallocateBatch(slab)")
            {
                return;
            }
            let mut next = (*head).next;
            if !walk_link_plausible(next, "DeallocateBatch(next)", 0) {
                next = core::ptr::null_mut();
            }
            let arena_index = (*(*head).slab).arena_index as usize;
            if arena_heads[arena_index].is_null() {
                arena_heads[arena_index] = head;
                arena_tails[arena_index] = head;
            } else {
                (*arena_tails[arena_index]).next = head;
                arena_tails[arena_index] = head;
            }
            (*head).next = core::ptr::null_mut();
            head = next;
        }

        // Phase 2: within each arena, split by size class using per-block
        // metadata, then push each class run to the pending queue or process
        // directly if the class lock is free.
        for i in 0..NUM_ARENAS {
            if arena_heads[i].is_null() {
                continue;
            }

            let mut cls_heads: [*mut FreeBlock; NUM_SIZE_CLASSES] =
                [core::ptr::null_mut(); NUM_SIZE_CLASSES];
            let mut cls_tails: [*mut FreeBlock; NUM_SIZE_CLASSES] =
                [core::ptr::null_mut(); NUM_SIZE_CLASSES];
            let mut present_idx = [0u16; NUM_SIZE_CLASSES];
            let mut present_count = 0usize;

            let mut curr = arena_heads[i];
            while !curr.is_null() {
                if !walk_link_plausible(curr, "DeallocateBatch(class)", 0)
                    || !block_slab_usable(curr, "DeallocateBatch(class slab)")
                {
                    curr = core::ptr::null_mut();
                    break;
                }
                let mut next = (*curr).next; // save: we rewire curr below
                if !walk_link_plausible(next, "DeallocateBatch(class next)", 0) {
                    next = core::ptr::null_mut();
                }
                let cls = size_to_class_index((*(*curr).slab).block_size);
                if cls_heads[cls].is_null() {
                    cls_heads[cls] = curr;
                    cls_tails[cls] = curr;
                    if present_count < NUM_SIZE_CLASSES {
                        present_idx[present_count] = cls as u16;
                        present_count += 1;
                    }
                } else {
                    (*cls_tails[cls]).next = curr;
                    cls_tails[cls] = curr;
                }
                (*curr).next = core::ptr::null_mut();
                curr = next;
            }

            for pi in 0..present_count {
                let class_index = present_idx[pi] as usize;
                let list = cls_heads[class_index];
                let arena = &self.arenas[i];

                if arena.class_locks[class_index].try_acquire() {
                    self.process_batch_locked(i as u32, class_index, list);
                    arena.class_locks[class_index].release();
                } else {
                    // Contended: lock-free MPSC handoff (unchanged protocol).
                    let tail = cls_tails[class_index];
                    let pl = &arena.pending_returns[class_index];
                    let mut old_head = pl.head.load(Ordering::Relaxed);
                    loop {
                        (*tail).next = old_head;
                        match pl.head.compare_exchange_weak(
                            old_head,
                            list,
                            Ordering::Release,
                            Ordering::Relaxed,
                        ) {
                            Ok(_) => break,
                            Err(cur) => old_head = cur,
                        }
                    }
                    stats::count_pending_push();
                }
            }
        }
    }

    /// Bypasses slabs for allocations > MAX_SLAB_SIZE, uses the global large
    /// block cache.
    pub unsafe fn allocate_large(&self, size: usize) -> *mut u8 {
        let page_size = os_memory::page_size();
        // Defined wrap, as in the C++: a size at the guard boundary (the
        // largest the caller can pass) overflows the left-to-right sum's
        // intermediate; the wrapped result is what the OS request sees and
        // fails on. Rust dev builds would panic on a plain add here.
        let alloc_size = size.wrapping_add(page_size).wrapping_sub(1) & !(page_size - 1);
        if should_fail_allocation_for_test() {
            return core::ptr::null_mut();
        }
        let p = page_heap_allocate(alloc_size);
        if !p.is_null() {
            stats::count_os_alloc(alloc_size);
            #[cfg(feature = "debug-mode")]
            {
                // A page-cache span may have previously served as a SLAB:
                // its first and last pages then carry slab/block metadata,
                // which the large-allocation reuse check would misread as a
                // use-after-free write. Pre-fill the sampled windows with
                // the FRESH pattern so the check stays exact for user data.
                let window = alloc_size.min(1024);
                core::ptr::write_bytes(p, debug_pat::FRESH, window);
                core::ptr::write_bytes(p.add(alloc_size - window), debug_pat::FRESH, window);
            }
        }
        p
    }

    pub unsafe fn deallocate_large(&self, ptr: *mut u8, size: usize) {
        let page_size = os_memory::page_size();
        let alloc_size = (size + page_size - 1) & !(page_size - 1);
        page_heap_free(ptr, alloc_size);
        stats::count_os_free(alloc_size);
    }

    /// Return every span of the global page cache to the OS, after the
    /// pending queues are drained into their slabs so that slabs emptied
    /// this way are released too.
    pub fn purge_page_cache(&self) -> usize {
        unsafe {
            // Step 1: drain every pending-return queue first. Deferred
            // (lock-free) hand-offs park freed blocks without doing slab
            // work; if nobody ever refills those classes again the blocks -
            // and the slabs they came from - stay resident. Draining here
            // returns them to the slabs, so the slabs it empties reach the
            // page cache and step 2 releases them.
            for a in 0..NUM_ARENAS {
                let arena = &self.arenas[a];
                for c in 0..NUM_SIZE_CLASSES {
                    let _lock = SpinGuard::new(&arena.class_locks[c]);
                    self.drain_pending_returns(a as u32, c);
                }
            }
        }
        // Step 2: return every span of the global page cache to the OS.
        // Blocks and large spans parked in thread caches are not touched;
        // that is purge_thread_cache(), for the calling thread only.
        purge_page_cache_locked()
    }

    /// Reports (stderr) every arena slab-list head, pending queue head, and
    /// page-bin head pointing into [lo, hi); returns the hit count.
    /// Read-only inspection of internal pointer arrays.
    pub fn audit_pointers(&self, lo: *const c_void, hi: *const c_void) -> usize {
        use std::io::Write;
        let low = lo as usize;
        let high = hi as usize;
        let mut hits = 0usize;
        unsafe {
            for a in 0..NUM_ARENAS {
                let arena = &self.arenas[a];
                for c in 0..NUM_SIZE_CLASSES {
                    let partial = arena.partial_slabs[c].load(Ordering::Relaxed);
                    if (partial as usize) >= low && (partial as usize) < high {
                        let _ = writeln!(
                            std::io::stderr(),
                            "[fastalloc-audit] arena {} class {} partial_slabs head={:p} -> IN RANGE",
                            a, c, partial
                        );
                        hits += 1;
                    }
                    let full = arena.full_slabs[c].load(Ordering::Relaxed);
                    if (full as usize) >= low && (full as usize) < high {
                        let _ =
                            writeln!(
                            std::io::stderr(),
                            "[fastalloc-audit] arena {} class {} full_slabs head={:p} -> IN RANGE",
                            a, c, full
                        );
                        hits += 1;
                    }
                    let pending = arena.pending_returns[c].head.load(Ordering::Relaxed);
                    if (pending as usize) >= low && (pending as usize) < high {
                        let _ = writeln!(
                            std::io::stderr(),
                            "[fastalloc-audit] arena {} class {} pending head={:p} -> IN RANGE",
                            a,
                            c,
                            pending
                        );
                        hits += 1;
                    }
                }
            }
            for p in 1..=MAX_CACHED_PAGES {
                let node = *PAGE_BINS[p].head.get();
                if (node as usize) >= low && (node as usize) < high {
                    let _ = writeln!(
                        std::io::stderr(),
                        "[fastalloc-audit] page bin {} head={:p} -> IN RANGE",
                        p,
                        node
                    );
                    hits += 1;
                }
            }
        }
        hits
    }
}
