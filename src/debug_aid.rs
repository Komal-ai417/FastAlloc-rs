//! Port of `src/debug_aid.h` + `src/debug_aid.cpp`.
//!
//! Allocation registry, canary helpers, logging, statistics, leak dump and
//! violation reporting. Everything here is either compiled out (release) or
//! explicitly gated at runtime. Release builds pay zero cost.

#![allow(dead_code)]

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicIsize, AtomicU32, AtomicUsize, Ordering};
#[cfg(feature = "debug-mode")]
use std::sync::Mutex;

#[cfg(feature = "debug-mode")]
use crate::config::debug_pat;

/// FastAllocStats lives in fast_alloc.rs (the public API module); the stats
/// namespace fills one here.
// ===========================================================================
// Thread id helper (Linux gettid / Win GetCurrentThreadId)
// ===========================================================================
pub fn current_thread_id() -> u64 {
    #[cfg(windows)]
    {
        extern "system" {
            fn GetCurrentThreadId() -> u32;
        }
        unsafe { GetCurrentThreadId() as u64 }
    }
    #[cfg(not(windows))]
    {
        #[cfg(target_os = "linux")]
        unsafe {
            libc::syscall(libc::SYS_gettid) as u64
        }
        #[cfg(not(target_os = "linux"))]
        {
            // pthread_self() as the diagnostic id (macOS/BSD path of the C++).
            unsafe { libc::pthread_self() as u64 }
        }
    }
}

// ===========================================================================
// Logging (feature "logging" == FASTALLOC_LOGGING)
// ===========================================================================
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(i32)]
pub enum LogLevel {
    Off = 0,
    Error = 1,
    Warning = 2,
    Info = 3,
    Debug = 4,
    Trace = 5,
}

#[cfg(feature = "logging")]
mod logging {
    use super::*;
    use core::sync::atomic::AtomicI32;
    use std::io::Write;
    use std::sync::Mutex;

    // -1 = uninitialized, -2 = this process is reading the environment for
    // the level right now (see resolve_level), >= 0 = the level in force.
    pub static G_LOG_LEVEL: AtomicI32 = AtomicI32::new(-1);
    static G_LOG_MUTEX: Mutex<()> = Mutex::new(());

    fn initial_log_level() -> i32 {
        if let Ok(env) = std::env::var("FASTALLOC_LOG_LEVEL") {
            if !env.is_empty() {
                let mut v: i32 = env.trim().parse().unwrap_or(0);
                v = v.clamp(0, 5);
                return v;
            }
        }
        if cfg!(feature = "debug-mode") {
            LogLevel::Warning as i32
        } else {
            LogLevel::Off as i32
        }
    }

    /// The log level in force, reading the environment at most once per
    /// process.
    ///
    /// The level MUST be cached: log_enabled runs inside the allocation
    /// paths, and reading the environment is not re-entrancy free. On
    /// Windows every std::env::var call allocates (the key is encoded to
    /// UTF-16 into a heap Vec through the global allocator), so an
    /// uncached read inside fast_malloc re-enters fast_malloc before the
    /// thread's cache is registered - and the re-entered call reads the
    /// environment again, ad infinitum: a stack overflow the moment a
    /// logging build of this allocator is installed as #[global_allocator]
    /// (tests/test_global_allocator.rs does exactly that; the same jobs on
    /// Linux pass because the getenv lookup there never allocates).
    ///
    /// The -2 claim breaks that cycle: the one thread that is reading the
    /// environment answers the nested log_enabled of its own re-entrant
    /// allocation with Off, without touching the environment again. Until
    /// the real level lands, a nested call can miss a message it would
    /// later have logged; that window is a handful of allocations long and
    /// happens once per process.
    fn resolve_level() -> i32 {
        let current = G_LOG_LEVEL.load(Ordering::Relaxed);
        if current >= 0 {
            return current;
        }
        if current == -2 {
            // A re-entrant call from inside this very initialization: the
            // level is not known yet; Off is the quiet default.
            return LogLevel::Off as i32;
        }
        match G_LOG_LEVEL.compare_exchange(-1, -2, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => {
                let v = initial_log_level();
                // Install the level, but never over an explicit
                // log_set_level that raced with the environment read.
                match G_LOG_LEVEL.compare_exchange(-2, v, Ordering::Relaxed, Ordering::Relaxed) {
                    Ok(_) => v,
                    Err(set) => set,
                }
            }
            Err(cur) => {
                if cur == -2 {
                    // Another thread is mid-initialization: Off until it is
                    // done (the next call sees the installed level).
                    LogLevel::Off as i32
                } else {
                    cur
                }
            }
        }
    }

    pub fn log_set_level(level: LogLevel) {
        G_LOG_LEVEL.store(level as i32, Ordering::Relaxed);
    }

    pub fn log_get_level() -> LogLevel {
        let v = resolve_level();
        match v {
            0 => LogLevel::Off,
            1 => LogLevel::Error,
            2 => LogLevel::Warning,
            3 => LogLevel::Info,
            4 => LogLevel::Debug,
            _ => LogLevel::Trace,
        }
    }

    /// Port of LogEvent(level, event, fmt, ...): the message body is
    /// formatted at the call site.
    pub fn log_event(level: LogLevel, event: &str, body: String) {
        let current = resolve_level();
        if (level as i32) > current {
            return;
        }
        const NAMES: [&str; 6] = ["OFF", "ERROR", "WARN ", "INFO ", "DEBUG", "TRACE"];
        let idx = (level as i32).clamp(0, 5) as usize;
        let tid = current_thread_id();
        let _g = G_LOG_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _ = writeln!(
            std::io::stderr(),
            "[FastAlloc][{}][tid={}][{}] {}",
            NAMES[idx],
            tid,
            event,
            body
        );
    }

    /// Fast-path gate for trace-level formatting (avoids building the String
    /// when the level is compiled in but disabled at runtime). After the
    /// one-time initialization this is a single relaxed load (see
    /// resolve_level: the cached level keeps the allocation paths free of
    /// environment reads, and so of the re-entrancy of their Windows
    /// implementation).
    pub fn log_enabled(level: LogLevel) -> bool {
        (level as i32) <= resolve_level()
    }
}

#[cfg(feature = "logging")]
#[allow(unused_imports)]
pub use logging::{log_enabled, log_event, log_get_level, log_set_level};

#[cfg(not(feature = "logging"))]
#[allow(unused_imports)] // log_event / log_get_level are used by other cfg arms only
pub use logging_off::{log_event, log_get_level, log_set_level};
#[cfg(not(feature = "logging"))]
mod logging_off {
    use super::*;
    #[inline]
    pub fn log_event(_level: LogLevel, _event: &str, _body: String) {}
    #[inline]
    pub fn log_set_level(_level: LogLevel) {}
    #[inline]
    pub fn log_get_level() -> LogLevel {
        LogLevel::Off
    }
}

// ===========================================================================
// Statistics
// ===========================================================================
// Internal counter helpers (relaxed atomics; contention is acceptable given
// the call frequency and the diagnostic value). The public FastAllocStats
// struct lives in fast_alloc.rs; the TLS caches batch counts locally and
// flush them here, which keeps the alloc/free fast path free of shared
// cache-line traffic.
pub mod stats {
    use super::*;
    use crate::fast_alloc::FastAllocStats;
    use std::sync::Mutex;

    static G_SMALL_ALLOCS: AtomicUsize = AtomicUsize::new(0);
    static G_SMALL_FREES: AtomicUsize = AtomicUsize::new(0);
    static G_LARGE_ALLOCS: AtomicUsize = AtomicUsize::new(0);
    static G_LARGE_FREES: AtomicUsize = AtomicUsize::new(0);
    static G_REALLOCS: AtomicUsize = AtomicUsize::new(0);
    static G_LIVE_BLOCKS: AtomicUsize = AtomicUsize::new(0);
    static G_LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
    static G_PEAK_LIVE_BLOCKS: AtomicUsize = AtomicUsize::new(0);
    static G_PEAK_LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
    static G_OS_ALLOCS: AtomicUsize = AtomicUsize::new(0);
    static G_OS_FREES: AtomicUsize = AtomicUsize::new(0);
    static G_OS_BYTES_LIVE: AtomicUsize = AtomicUsize::new(0);
    static G_PAGE_CACHE_HITS: AtomicUsize = AtomicUsize::new(0);
    static G_PAGE_CACHE_BYTES: AtomicUsize = AtomicUsize::new(0);
    static G_PAGE_CACHE_EVICTIONS: AtomicUsize = AtomicUsize::new(0);
    static G_TLS_MISSES: AtomicUsize = AtomicUsize::new(0);
    static G_PENDING_PUSHES: AtomicUsize = AtomicUsize::new(0);
    static G_TLS_CREATED: AtomicUsize = AtomicUsize::new(0);
    static G_TLS_DESTROYED: AtomicUsize = AtomicUsize::new(0);

    // Publication lock. The thread caches batch their counts and hand a
    // batch over as several independent counter updates. A snapshot taken in
    // the middle of such a hand-over reads the alloc counters without the
    // free counters of the same batch, and the process-wide balance the
    // callers assert on (allocs == frees once every block of a thread is
    // released) is off by the batch. A batch is therefore published - and a
    // snapshot reads the counters - under this lock. Single-counter updates
    // need no lock: each is atomic by itself.
    static PUBLISH_LOCK: Mutex<()> = Mutex::new(());

    /// Serializes one batch publication (see `TlsCache::flush_stats`) or one
    /// consistent snapshot. The critical section only touches atomics, so it
    /// is short and never re-enters the allocator.
    pub fn lock_publication() -> std::sync::MutexGuard<'static, ()> {
        PUBLISH_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ------------------------------------------------------------------
    // Pending batches
    //
    // A batch that a thread cache has not published yet is the other half
    // of a consistent snapshot. It stays unpublished until that thread calls
    // fast_alloc_stats(), crosses the flush threshold or exits, and a thread
    // that stops with frees pending (a worker that released its last blocks
    // and is on its way out) would otherwise leave the process-wide balance
    // short by exactly those frees until its exit destructor runs - which can
    // be after another thread has already taken its snapshots.
    //
    // Every cache therefore owns one pending slot, a cache line that only
    // its owning thread writes. Each counted operation mirrors the affected
    // counters of the unpublished batch into the slot with a relaxed store
    // (no read-modify-write: no contention on the allocation path), and a
    // snapshot adds the mirrors of all slots to the published counters. A
    // thread caught between two of the stores of one operation contributes
    // that operation only partly, which is an allocation in flight.
    // ------------------------------------------------------------------

    /// Mirror of one thread cache's unpublished batch. Written only by the
    /// owning thread, read by `snapshot`.
    #[repr(C, align(64))]
    pub struct PendingSlot {
        small_allocs: AtomicUsize,
        small_frees: AtomicUsize,
        large_allocs: AtomicUsize,
        large_frees: AtomicUsize,
        reallocs: AtomicUsize,
        // Allocated bytes minus freed bytes of the unpublished batch.
        live_bytes: AtomicIsize,
    }
    const _: () = assert!(core::mem::size_of::<PendingSlot>() == 64);

    impl PendingSlot {
        const fn new() -> Self {
            PendingSlot {
                small_allocs: AtomicUsize::new(0),
                small_frees: AtomicUsize::new(0),
                large_allocs: AtomicUsize::new(0),
                large_frees: AtomicUsize::new(0),
                reallocs: AtomicUsize::new(0),
                live_bytes: AtomicIsize::new(0),
            }
        }

        #[inline]
        pub fn store_small_alloc(&self, count: usize, live_bytes: isize) {
            self.small_allocs.store(count, Ordering::Relaxed);
            self.live_bytes.store(live_bytes, Ordering::Relaxed);
        }
        #[inline]
        pub fn store_small_free(&self, count: usize, live_bytes: isize) {
            self.small_frees.store(count, Ordering::Relaxed);
            self.live_bytes.store(live_bytes, Ordering::Relaxed);
        }
        #[inline]
        pub fn store_large_alloc(&self, count: usize, live_bytes: isize) {
            self.large_allocs.store(count, Ordering::Relaxed);
            self.live_bytes.store(live_bytes, Ordering::Relaxed);
        }
        #[inline]
        pub fn store_large_free(&self, count: usize, live_bytes: isize) {
            self.large_frees.store(count, Ordering::Relaxed);
            self.live_bytes.store(live_bytes, Ordering::Relaxed);
        }
        #[inline]
        pub fn store_realloc(&self, count: usize) {
            self.reallocs.store(count, Ordering::Relaxed);
        }

        /// The batch was published (or the cache is being re-initialised):
        /// the slot mirrors an empty batch.
        pub fn clear(&self) {
            self.small_allocs.store(0, Ordering::Relaxed);
            self.small_frees.store(0, Ordering::Relaxed);
            self.large_allocs.store(0, Ordering::Relaxed);
            self.large_frees.store(0, Ordering::Relaxed);
            self.reallocs.store(0, Ordering::Relaxed);
            self.live_bytes.store(0, Ordering::Relaxed);
        }
    }

    // The slots are a static array: a thread cache is created from inside
    // the allocator, which must not allocate for it. A cache that finds no
    // slot free publishes its batch on every operation instead, so its
    // counts are never invisible either (see `TlsCache::count_small_alloc`).
    const K_PENDING_SLOTS: usize = 1024;

    static PENDING_SLOTS: [PendingSlot; K_PENDING_SLOTS] =
        [const { PendingSlot::new() }; K_PENDING_SLOTS];

    // Slots are handed out once per freshly mapped thread cache and returned
    // when that cache's storage goes back to the OS.
    struct SlotPool {
        next_unused: usize,
        free: [u16; K_PENDING_SLOTS],
        free_len: usize,
    }
    // SAFETY: the pool is only accessed with SLOT_LOCK held.
    struct SlotPoolCell(UnsafeCell<SlotPool>);
    unsafe impl Sync for SlotPoolCell {}

    static SLOT_LOCK: crate::global_heap::SpinLock = crate::global_heap::SpinLock::new();
    static SLOT_POOL: SlotPoolCell = SlotPoolCell(UnsafeCell::new(SlotPool {
        next_unused: 0,
        free: [0; K_PENDING_SLOTS],
        free_len: 0,
    }));
    // Slots below this index have been handed out at some point; a snapshot
    // scans exactly those.
    static PENDING_SLOTS_USED: AtomicUsize = AtomicUsize::new(0);

    /// Hands out the pending slot of a new thread cache. Returns null when
    /// every slot is in use.
    pub fn acquire_pending_slot() -> *mut PendingSlot {
        unsafe {
            SLOT_LOCK.acquire();
            let pool = &mut *SLOT_POOL.0.get();
            let index = if pool.free_len > 0 {
                pool.free_len -= 1;
                pool.free[pool.free_len] as usize
            } else if pool.next_unused < K_PENDING_SLOTS {
                let index = pool.next_unused;
                pool.next_unused += 1;
                index
            } else {
                SLOT_LOCK.release();
                return core::ptr::null_mut();
            };
            SLOT_LOCK.release();
            let mut used = PENDING_SLOTS_USED.load(Ordering::Relaxed);
            while used < index + 1 {
                match PENDING_SLOTS_USED.compare_exchange_weak(
                    used,
                    index + 1,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(cur) => used = cur,
                }
            }
            // SAFETY: a slot is handed out to one cache at a time, and only
            // that cache accesses it, through its atomics.
            core::ptr::addr_of!(PENDING_SLOTS[index]) as *mut PendingSlot
        }
    }

    /// Returns a slot whose cache is gone. The slot is cleared first, so a
    /// snapshot never reads a released batch.
    ///
    /// # Safety
    /// `slot` must be a pointer obtained from `acquire_pending_slot` and not
    /// handed back since; the caller must be its only user.
    pub unsafe fn release_pending_slot(slot: *mut PendingSlot) {
        if slot.is_null() {
            return;
        }
        (*slot).clear();
        let base = core::ptr::addr_of!(PENDING_SLOTS[0]) as usize;
        let index = (slot as usize - base) / core::mem::size_of::<PendingSlot>();
        SLOT_LOCK.acquire();
        let pool = &mut *SLOT_POOL.0.get();
        if pool.free_len < K_PENDING_SLOTS {
            pool.free[pool.free_len] = index as u16;
            pool.free_len += 1;
        }
        SLOT_LOCK.release();
    }

    // Sanity ceiling for peak ratcheting: batched cross-thread flushes can
    // apply a free batch before the matching alloc batch lands, transiently
    // wrapping the running counters. A wrapped snapshot is ~SIZE_MAX and must
    // never ratchet a peak; anything above 2^63 is not a plausible live-set
    // reading.
    const K_PEAK_SANITY_CEILING: usize = 1usize << 63;

    /// Raises the peak counters to a live-set reading.
    fn ratchet_peaks(blocks: usize, bytes: usize) {
        if blocks < K_PEAK_SANITY_CEILING {
            let mut peak = G_PEAK_LIVE_BLOCKS.load(Ordering::Relaxed);
            while blocks > peak {
                match G_PEAK_LIVE_BLOCKS.compare_exchange_weak(
                    peak,
                    blocks,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(cur) => peak = cur,
                }
            }
        }
        if bytes < K_PEAK_SANITY_CEILING {
            let mut peak = G_PEAK_LIVE_BYTES.load(Ordering::Relaxed);
            while bytes > peak {
                match G_PEAK_LIVE_BYTES.compare_exchange_weak(
                    peak,
                    bytes,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(cur) => peak = cur,
                }
            }
        }
    }

    fn bump_live(n: u64, bytes: usize) {
        G_LIVE_BLOCKS.fetch_add(n as usize, Ordering::Relaxed);
        G_LIVE_BYTES.fetch_add(bytes, Ordering::Relaxed);
        ratchet_peaks(
            G_LIVE_BLOCKS.load(Ordering::Relaxed),
            G_LIVE_BYTES.load(Ordering::Relaxed),
        );
    }
    fn drop_live(n: u64, bytes: usize) {
        // Plain subtract, NO zero-clamp: batched cross-thread flushes can
        // land a free batch before its alloc batch, transiently wrapping
        // the counter until the matching add arrives. Clamping to zero would
        // DESTROY the net-zero alloc/free balance (see the C++ original).
        G_LIVE_BLOCKS.fetch_sub(n as usize, Ordering::Relaxed);
        G_LIVE_BYTES.fetch_sub(bytes, Ordering::Relaxed);
    }

    pub fn count_small_alloc(n: u64, bytes: usize) {
        G_SMALL_ALLOCS.fetch_add(n as usize, Ordering::Relaxed);
        bump_live(n, bytes);
    }
    pub fn count_small_free(n: u64, bytes: usize) {
        G_SMALL_FREES.fetch_add(n as usize, Ordering::Relaxed);
        drop_live(n, bytes);
    }
    pub fn count_large_alloc(n: u64, bytes: usize) {
        G_LARGE_ALLOCS.fetch_add(n as usize, Ordering::Relaxed);
        bump_live(n, bytes);
    }
    pub fn count_large_free(n: u64, bytes: usize) {
        G_LARGE_FREES.fetch_add(n as usize, Ordering::Relaxed);
        drop_live(n, bytes);
    }
    pub fn count_realloc(n: u64) {
        G_REALLOCS.fetch_add(n as usize, Ordering::Relaxed);
    }

    /// Applies one thread cache's batch to the counters. The caller holds the
    /// publication lock (`TlsCache::flush_stats`).
    pub fn publish_batch(
        small_allocs: u64,
        small_frees: u64,
        large_allocs: u64,
        large_frees: u64,
        reallocs: u64,
        live_bytes: i64,
    ) {
        G_SMALL_ALLOCS.fetch_add(small_allocs as usize, Ordering::Relaxed);
        G_SMALL_FREES.fetch_add(small_frees as usize, Ordering::Relaxed);
        G_LARGE_ALLOCS.fetch_add(large_allocs as usize, Ordering::Relaxed);
        G_LARGE_FREES.fetch_add(large_frees as usize, Ordering::Relaxed);
        G_REALLOCS.fetch_add(reallocs as usize, Ordering::Relaxed);
        // Wrapping adds, NO zero-clamp, like drop_live: a batch can free more
        // than it allocated (its blocks were counted by an earlier batch).
        let blocks = (small_allocs + large_allocs).wrapping_sub(small_frees + large_frees);
        G_LIVE_BLOCKS.fetch_add(blocks as usize, Ordering::Relaxed);
        G_LIVE_BYTES.fetch_add(live_bytes as usize, Ordering::Relaxed);
        ratchet_peaks(
            G_LIVE_BLOCKS.load(Ordering::Relaxed),
            G_LIVE_BYTES.load(Ordering::Relaxed),
        );
    }
    pub fn count_os_alloc(bytes: usize) {
        G_OS_ALLOCS.fetch_add(1, Ordering::Relaxed);
        G_OS_BYTES_LIVE.fetch_add(bytes, Ordering::Relaxed);
    }
    pub fn count_os_free(bytes: usize) {
        G_OS_FREES.fetch_add(1, Ordering::Relaxed);
        G_OS_BYTES_LIVE.fetch_sub(bytes, Ordering::Relaxed);
    }
    pub fn count_page_cache_hit() {
        G_PAGE_CACHE_HITS.fetch_add(1, Ordering::Relaxed);
    }
    pub fn count_page_cache_store(bytes: usize) {
        G_PAGE_CACHE_BYTES.fetch_add(bytes, Ordering::Relaxed);
    }
    pub fn count_page_cache_evict(bytes: usize) {
        G_PAGE_CACHE_BYTES.fetch_sub(bytes, Ordering::Relaxed);
        G_PAGE_CACHE_EVICTIONS.fetch_add(1, Ordering::Relaxed);
    }
    // A span popped back into service leaves the cache: subtract the
    // parked-bytes stat without counting an eviction.
    pub fn count_page_cache_remove(bytes: usize) {
        G_PAGE_CACHE_BYTES.fetch_sub(bytes, Ordering::Relaxed);
    }
    // A span dropped on free because a retention cap was full never parked
    // any bytes: count the eviction decision but leave the parked-bytes stat
    // alone.
    pub fn count_page_cache_bypass() {
        G_PAGE_CACHE_EVICTIONS.fetch_add(1, Ordering::Relaxed);
    }
    pub fn count_pending_push() {
        G_PENDING_PUSHES.fetch_add(1, Ordering::Relaxed);
    }
    pub fn count_tls_misses() {
        G_TLS_MISSES.fetch_add(1, Ordering::Relaxed);
    }
    pub fn count_tls_create() {
        G_TLS_CREATED.fetch_add(1, Ordering::Relaxed);
    }
    pub fn count_tls_destroy() {
        G_TLS_DESTROYED.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(out: &mut FastAllocStats) {
        // Every counter as of one moment: no half-published batch (see
        // PUBLISH_LOCK), and with the batches the thread caches have not
        // published yet (see PendingSlot).
        let _publication = lock_publication();
        let mut small_allocs = G_SMALL_ALLOCS.load(Ordering::Relaxed);
        let mut small_frees = G_SMALL_FREES.load(Ordering::Relaxed);
        let mut large_allocs = G_LARGE_ALLOCS.load(Ordering::Relaxed);
        let mut large_frees = G_LARGE_FREES.load(Ordering::Relaxed);
        let mut reallocs = G_REALLOCS.load(Ordering::Relaxed);
        let mut live_blocks = G_LIVE_BLOCKS.load(Ordering::Relaxed);
        let mut live_bytes = G_LIVE_BYTES.load(Ordering::Relaxed);
        let used = PENDING_SLOTS_USED.load(Ordering::Relaxed);
        for slot in &PENDING_SLOTS[..used] {
            let sa = slot.small_allocs.load(Ordering::Relaxed);
            let sf = slot.small_frees.load(Ordering::Relaxed);
            let la = slot.large_allocs.load(Ordering::Relaxed);
            let lf = slot.large_frees.load(Ordering::Relaxed);
            small_allocs = small_allocs.wrapping_add(sa as usize);
            small_frees = small_frees.wrapping_add(sf as usize);
            large_allocs = large_allocs.wrapping_add(la as usize);
            large_frees = large_frees.wrapping_add(lf as usize);
            reallocs = reallocs.wrapping_add(slot.reallocs.load(Ordering::Relaxed) as usize);
            live_blocks = live_blocks.wrapping_add((sa + la).wrapping_sub(sf + lf) as usize);
            live_bytes = live_bytes.wrapping_add(slot.live_bytes.load(Ordering::Relaxed) as usize);
        }
        drop(_publication);

        // The peak is never below the live set it is reported next to: the
        // batches of threads that allocate and free again between two
        // flushes are visible here first.
        #[cfg(feature = "debug-mode")]
        {
            // Registry values are exact - prefer them over the approximate
            // atomics. Process-wide, like the atomics they replace.
            live_blocks = registry().live_count_all_threads();
            live_bytes = registry().live_bytes_all_threads();
        }
        ratchet_peaks(live_blocks, live_bytes);

        out.small_allocs = small_allocs;
        out.small_frees = small_frees;
        out.large_allocs = large_allocs;
        out.large_frees = large_frees;
        out.reallocs = reallocs;
        out.current_live_blocks = live_blocks;
        out.current_live_bytes = live_bytes;
        out.peak_live_blocks = G_PEAK_LIVE_BLOCKS.load(Ordering::Relaxed);
        out.peak_live_bytes = G_PEAK_LIVE_BYTES.load(Ordering::Relaxed);
        out.os_alloc_calls = G_OS_ALLOCS.load(Ordering::Relaxed);
        out.os_free_calls = G_OS_FREES.load(Ordering::Relaxed);
        out.os_bytes_live = G_OS_BYTES_LIVE.load(Ordering::Relaxed);
        out.page_cache_hits = G_PAGE_CACHE_HITS.load(Ordering::Relaxed);
        out.page_cache_bytes = G_PAGE_CACHE_BYTES.load(Ordering::Relaxed);
        out.page_cache_evictions = G_PAGE_CACHE_EVICTIONS.load(Ordering::Relaxed);
        out.tls_cache_misses = G_TLS_MISSES.load(Ordering::Relaxed);
        out.pending_queue_pushes = G_PENDING_PUSHES.load(Ordering::Relaxed);
        out.thread_caches_created = G_TLS_CREATED.load(Ordering::Relaxed);
        out.thread_caches_destroyed = G_TLS_DESTROYED.load(Ordering::Relaxed);
    }
}

// ===========================================================================
// Allocation registry (FASTALLOC_DEBUG only)
// ===========================================================================
// Sharded, mutex-protected open-addressing hash map ptr -> allocation record.
// Purpose:
//   - double-free detection      (erase of a pointer that is not live)
//   - invalid-free detection     (erase of a pointer never allocated by us)
//   - exact leak reporting       (records still present at dump time)
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct AllocRecord {
    pub ptr: *mut c_void,
    pub size: usize,   // user-requested size
    pub usable: usize, // usable bytes (class size - USER_OFFSET)
    pub sequence: usize,
    pub thread_id: u64,
    pub class_or_large: u32, // small: size class index; large: 0xFFFFFFFF
}

const K_TOMBSTONE: usize = 0x1;
#[inline]
fn is_tombstone(p: *mut c_void) -> bool {
    p as usize == K_TOMBSTONE
}
#[inline]
fn tombstone() -> *mut c_void {
    K_TOMBSTONE as *mut c_void
}

#[inline]
fn hash_ptr(p: *mut c_void, mask: usize) -> usize {
    // Fibonacci hashing for pointer values.
    let v = (p as usize) >> 4; // blocks are at least 16B aligned
    v.wrapping_mul(0x9E3779B97F4A7C15) & mask
}

#[cfg(feature = "debug-mode")]
pub struct AllocRegistry {
    shards: [Mutex<Shard>; 16],
    sequence: AtomicUsize,
}

#[cfg(feature = "debug-mode")]
struct Shard {
    table: *mut AllocRecord, // open addressing, capacity power of 2 (libc::malloc)
    capacity: usize,
    count: usize,
    tombstones: usize,
    live_bytes: usize,
}

#[cfg(feature = "debug-mode")]
impl Shard {
    const fn empty() -> Self {
        Shard {
            table: core::ptr::null_mut(),
            capacity: 0,
            count: 0,
            tombstones: 0,
            live_bytes: 0,
        }
    }
    const K_INITIAL_CAPACITY: usize = 1024; // power of two

    fn ensure_table(&mut self) {
        if !self.table.is_null() {
            return;
        }
        // Registry memory comes from the C library heap on purpose: it must
        // never be served by FastAlloc itself (re-entrancy hazard).
        // Construction-time OOM is FATAL, not degradable: a debug build
        // running with a dead registry would silently miss every double
        // free / invalid free / leak it exists to catch.
        let bytes = Self::K_INITIAL_CAPACITY * core::mem::size_of::<AllocRecord>();
        unsafe {
            let t = libc::malloc(bytes) as *mut AllocRecord;
            if t.is_null() {
                use std::io::Write;
                let _ = std::io::stderr().write_all(
                    b"FastAlloc FATAL: AllocRegistry shard table allocation failed at \
                     startup (libc::malloc OOM); refusing to run a debug build with a dead \
                     registry - aborting.\n",
                );
                std::process::abort();
            }
            core::ptr::write_bytes(t, 0, Self::K_INITIAL_CAPACITY);
            self.table = t;
            self.capacity = Self::K_INITIAL_CAPACITY;
        }
    }

    fn grow(&mut self) {
        // Overflow guard: new_cap * sizeof(AllocRecord) must be representable.
        if self.capacity > usize::MAX / (2 * core::mem::size_of::<AllocRecord>()) {
            return; // stay at current capacity; load factor degrades, stays correct
        }
        let new_cap = self.capacity * 2;
        unsafe {
            let nt =
                libc::malloc(new_cap * core::mem::size_of::<AllocRecord>()) as *mut AllocRecord;
            if nt.is_null() {
                return; // stay at current capacity; load factor degrades but stays correct
            }
            core::ptr::write_bytes(nt, 0, new_cap);
            for i in 0..self.capacity {
                let rec = &*self.table.add(i);
                if !rec.ptr.is_null() && !is_tombstone(rec.ptr) {
                    let mut slot = hash_ptr(rec.ptr, new_cap - 1);
                    while !(*nt.add(slot)).ptr.is_null() {
                        slot = (slot + 1) & (new_cap - 1);
                    }
                    *nt.add(slot) = *rec;
                }
            }
            libc::free(self.table.cast::<c_void>());
            self.table = nt;
            self.capacity = new_cap;
            self.tombstones = 0; // rebuild drops all tombstones
        }
    }

    fn insert(
        &mut self,
        seq: &AtomicUsize,
        rec: AllocRecord,
        existing: &mut Option<AllocRecord>,
    ) -> bool {
        self.ensure_table();
        // Rehash on high load INCLUDING tombstones: insert/erase churn creates
        // tombstones which would otherwise slow probes indefinitely.
        if (self.count + self.tombstones) * 10 >= self.capacity * 7 {
            self.grow();
        }
        // Pre-check: if grow failed under OOM and the shard is completely
        // full, the insert cannot succeed - fail with a fatal diagnostic.
        if self.count + self.tombstones >= self.capacity {
            let mut info = ViolationInfo::new(Violation::InternalInvariant);
            info.ptr = rec.ptr;
            info.where_ = String::from(
                "AllocRegistry::insert: shard 100% full and grow cannot allocate (OOM); \
                 aborting instead of probing a full table",
            );
            report_violation(info);
        }
        let mut slot = hash_ptr(rec.ptr, self.capacity - 1);
        let mut first_tombstone = usize::MAX;
        let mut probes = 0usize;
        unsafe {
            while !(*self.table.add(slot)).ptr.is_null() {
                probes += 1;
                if probes > self.capacity {
                    let mut info = ViolationInfo::new(Violation::InternalInvariant);
                    info.ptr = rec.ptr;
                    info.where_ = String::from(
                        "AllocRegistry::insert: shard 100% full and grow cannot allocate \
                         (OOM); aborting instead of looping forever",
                    );
                    report_violation(info);
                }
                let cur = &*self.table.add(slot);
                if is_tombstone(cur.ptr) {
                    if first_tombstone == usize::MAX {
                        first_tombstone = slot;
                    }
                } else if cur.ptr == rec.ptr {
                    *existing = Some(*cur);
                    return false; // already live -> double allocation / double free
                }
                slot = (slot + 1) & (self.capacity - 1);
            }
        }
        if first_tombstone != usize::MAX {
            slot = first_tombstone;
            self.tombstones -= 1;
        }
        let mut stored = rec;
        stored.sequence = seq.fetch_add(1, Ordering::Relaxed);
        unsafe {
            *self.table.add(slot) = stored;
        }
        self.count += 1;
        self.live_bytes += rec.size;
        true
    }

    fn erase(&mut self, ptr: *mut c_void, out: &mut Option<AllocRecord>) -> bool {
        self.ensure_table();
        let mut slot = hash_ptr(ptr, self.capacity - 1);
        let mut probes = 0usize;
        unsafe {
            while !(*self.table.add(slot)).ptr.is_null() {
                probes += 1;
                if probes > self.capacity {
                    let mut info = ViolationInfo::new(Violation::InternalInvariant);
                    info.ptr = ptr;
                    info.where_ = String::from(
                        "AllocRegistry::erase: shard 100% full and grow cannot allocate \
                         (OOM); aborting instead of looping forever",
                    );
                    report_violation(info);
                }
                let cur = &*self.table.add(slot);
                if !is_tombstone(cur.ptr) && cur.ptr == ptr {
                    *out = Some(*cur);
                    if self.live_bytes >= cur.size {
                        self.live_bytes -= cur.size;
                    }
                    // Tombstone (not nullptr!) keeps probe chains intact.
                    (*self.table.add(slot)).ptr = tombstone();
                    self.count -= 1;
                    self.tombstones += 1;
                    return true;
                }
                slot = (slot + 1) & (self.capacity - 1);
            }
        }
        false // not live: invalid free or double free
    }
}

#[cfg(feature = "debug-mode")]
unsafe impl Sync for AllocRegistry {}

#[cfg(feature = "debug-mode")]
static REGISTRY: AllocRegistry = AllocRegistry {
    shards: [const { Mutex::new(Shard::empty()) }; 16],
    sequence: AtomicUsize::new(0),
};

#[cfg(feature = "debug-mode")]
#[allow(non_snake_case)]
pub fn registry() -> &'static AllocRegistry {
    &REGISTRY
}

#[cfg(feature = "debug-mode")]
impl AllocRegistry {
    pub fn insert(&self, rec: AllocRecord, existing: &mut Option<AllocRecord>) -> bool {
        let shard = ((rec.ptr as usize) >> 4) % 16;
        let mut s = self.shards[shard].lock().unwrap_or_else(|e| e.into_inner());
        s.insert(&self.sequence, rec, existing)
    }

    pub fn erase(&self, ptr: *mut c_void, out: &mut Option<AllocRecord>) -> bool {
        let shard = ((ptr as usize) >> 4) % 16;
        let mut s = self.shards[shard].lock().unwrap_or_else(|e| e.into_inner());
        s.erase(ptr, out)
    }

    /// Live blocks allocated by the calling thread.
    ///
    /// Every record is stamped with the id of the thread that made the
    /// allocation (`AllocRecord::thread_id`), and the live totals and the
    /// test reset are scoped to the calling thread. Rust's test harness runs
    /// the tests of one binary on parallel threads of one process, so a
    /// process-wide total would also count the blocks of every other test
    /// and a process-wide reset would erase them (their frees would then be
    /// reported as double frees). The process-wide figure is
    /// `live_count_all_threads`.
    pub fn live_count(&self) -> usize {
        self.live_on_thread(current_thread_id()).0
    }

    /// Live bytes allocated by the calling thread (see `live_count`).
    pub fn live_bytes(&self) -> usize {
        self.live_on_thread(current_thread_id()).1
    }

    /// Live blocks of the whole process, every thread included.
    pub fn live_count_all_threads(&self) -> usize {
        let mut n = 0;
        for s in &self.shards {
            n += s.lock().unwrap_or_else(|e| e.into_inner()).count;
        }
        n
    }

    /// Live bytes of the whole process, every thread included.
    pub fn live_bytes_all_threads(&self) -> usize {
        let mut n = 0;
        for s in &self.shards {
            n += s.lock().unwrap_or_else(|e| e.into_inner()).live_bytes;
        }
        n
    }

    /// (blocks, bytes) whose record names thread `tid` as its allocator.
    fn live_on_thread(&self, tid: u64) -> (usize, usize) {
        let mut blocks = 0;
        let mut bytes = 0;
        for s in &self.shards {
            let s = s.lock().unwrap_or_else(|e| e.into_inner());
            if s.table.is_null() {
                continue;
            }
            unsafe {
                for i in 0..s.capacity {
                    let rec = &*s.table.add(i);
                    if rec.ptr.is_null() || is_tombstone(rec.ptr) || rec.thread_id != tid {
                        continue;
                    }
                    blocks += 1;
                    bytes += rec.size;
                }
            }
        }
        (blocks, bytes)
    }

    pub fn dump_leaks(&self) {
        use std::io::Write;
        let mut out = std::io::stderr();
        let _ = writeln!(
            out,
            "\n================ FastAlloc LEAK REPORT ================"
        );
        let mut total = 0usize;
        let mut total_bytes = 0usize;
        for si in 0..16 {
            let mut s = self.shards[si].lock().unwrap_or_else(|e| e.into_inner());
            s.ensure_table();
            unsafe {
                for i in 0..s.capacity {
                    let rec = &*s.table.add(i);
                    if rec.ptr.is_null() || is_tombstone(rec.ptr) {
                        continue;
                    }
                    total += 1;
                    total_bytes += rec.size;
                    let _ = writeln!(
                        out,
                        "  LEAK ptr={:p} size={} (usable={}) class={} seq={} tid={}",
                        rec.ptr,
                        rec.size,
                        rec.usable,
                        if rec.class_or_large == 0xFFFFFFFF {
                            "LARGE"
                        } else {
                            "small"
                        },
                        rec.sequence,
                        rec.thread_id
                    );
                }
            }
        }
        if total == 0 {
            let _ = writeln!(out, "  No live allocations. All blocks freed. No leaks.");
        } else {
            let _ = writeln!(
                out,
                "  TOTAL: {} live allocations, {} bytes",
                total, total_bytes
            );
        }
        let _ = writeln!(
            out,
            "======================================================="
        );
    }

    /// Test seam: forgets the live records of the calling thread (see
    /// `live_count`). The records of other threads stay registered, so their
    /// frees are still recognised while tests run in parallel.
    ///
    /// Thread ids are recycled by the OS once a thread exits (Windows hands
    /// them out again at once), so this also drops records that a since
    /// exited thread left behind under the calling thread's id. That is what
    /// a test needs: it starts from a clean slate for its own id.
    pub fn reset_for_testing(&self) {
        let me = current_thread_id();
        for s in &self.shards {
            let mut s = s.lock().unwrap_or_else(|e| e.into_inner());
            if s.table.is_null() {
                continue;
            }
            unsafe {
                for i in 0..s.capacity {
                    let rec = &mut *s.table.add(i);
                    if rec.ptr.is_null() || is_tombstone(rec.ptr) || rec.thread_id != me {
                        continue;
                    }
                    // A tombstone, not a blank slot: the probe chains of the
                    // records that stay run through this table.
                    rec.ptr = tombstone();
                    s.count -= 1;
                    s.tombstones += 1;
                    if s.live_bytes >= rec.size {
                        s.live_bytes -= rec.size;
                    }
                }
            }
        }
    }
}

// ===========================================================================
// Violation reporting
// ===========================================================================
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum Violation {
    DoubleFree = 1,
    InvalidFree = 2,
    FrontCanaryBroken = 3,
    RearCanaryBroken = 4,
    PoisonDisturbed = 5,
    BadSlabMagic = 6,
    BadLargeMagic = 7,
    RegistryInconsistency = 8,
    InternalInvariant = 9,
    BadBlockHeader = 10,
}

pub struct ViolationInfo {
    pub kind: Violation,
    pub ptr: *mut c_void,
    pub size: usize,
    pub where_: String,
    pub caller: *mut c_void,
    pub record: AllocRecord,
    pub has_record: bool,
}

impl ViolationInfo {
    pub fn new(kind: Violation) -> Self {
        ViolationInfo {
            kind,
            ptr: core::ptr::null_mut(),
            size: 0,
            where_: String::new(),
            caller: return_address(),
            record: AllocRecord::default(),
            has_record: false,
        }
    }
}

// Return-address capture (FAST_RETURN_ADDRESS equivalent). Rust has no
// stable portable intrinsic for the caller's return address, so the
// violation report shows null here; the captured backtrace below carries
// the same diagnostic information.
pub fn return_address() -> *mut c_void {
    core::ptr::null_mut()
}

pub type ViolationHandler = fn(&ViolationInfo);

static G_HANDLER: AtomicUsize = AtomicUsize::new(0);

pub fn set_violation_handler(handler: Option<ViolationHandler>) {
    match handler {
        Some(h) => G_HANDLER.store(h as usize, Ordering::Release),
        None => G_HANDLER.store(0, Ordering::Release),
    }
}

fn default_violation_handler(info: &ViolationInfo) -> ! {
    use std::io::Write;
    let what = match info.kind {
        Violation::DoubleFree => "DOUBLE FREE",
        Violation::InvalidFree => "INVALID FREE (pointer not from FastAlloc)",
        Violation::FrontCanaryBroken => "BUFFER UNDERFLOW (front canary destroyed)",
        Violation::RearCanaryBroken => "BUFFER OVERFLOW (rear red zone destroyed)",
        Violation::PoisonDisturbed => "USE-AFTER-FREE WRITE (freed block modified)",
        Violation::BadSlabMagic => "CORRUPT SLAB HEADER (bad magic)",
        Violation::BadLargeMagic => "CORRUPT LARGE HEADER (bad magic)",
        Violation::RegistryInconsistency => "REGISTRY INCONSISTENCY",
        Violation::InternalInvariant => "INTERNAL INVARIANT VIOLATED",
        Violation::BadBlockHeader => {
            "CORRUPT BLOCK HEADER (block is not part of the slab it names)"
        }
    };
    let mut out = std::io::stderr();
    let _ = writeln!(out, "\n*** FastAlloc FATAL: {} ***", what);
    let _ = writeln!(out, "    pointer : {:p}", info.ptr);
    let _ = writeln!(out, "    size    : {}", info.size);
    let _ = writeln!(out, "    where   : {}", info.where_);
    let _ = writeln!(out, "    caller  : {:p}", info.caller);
    if info.has_record {
        let _ = writeln!(
            out,
            "    alloc'd : size={} seq={} tid={}",
            info.record.size, info.record.sequence, info.record.thread_id
        );
    }
    // Backtrace where available (port of the execinfo path).
    let bt = std::backtrace::Backtrace::force_capture();
    let _ = writeln!(out, "    backtrace:\n{}", bt);
    let _ = out.flush();
    std::process::abort();
}

/// Called internally by all debug checks. Never returns (the handler must
/// terminate or the process is left in an undefined state).
pub fn report_violation(info: ViolationInfo) -> ! {
    let h = G_HANDLER.load(Ordering::Acquire);
    if h != 0 {
        let handler: ViolationHandler = unsafe { core::mem::transmute(h) };
        handler(&info); // test hook; contract: terminate or unwind out
    }
    // Reached both when no handler is installed and when a misbehaving
    // custom handler RETURNS: the default handler then still terminates.
    default_violation_handler(&info)
}

/// Convenience: internal invariant violation with a message (used by
/// os_memory / slab / registry paths).
pub fn violation_fatal_internal(where_: &str, size: usize) -> ! {
    let mut info = ViolationInfo::new(Violation::InternalInvariant);
    info.where_ = String::from(where_);
    info.size = size;
    report_violation(info)
}

// ===========================================================================
// Canary / poison helpers (inline, debug builds only)
// ===========================================================================
#[cfg(feature = "debug-mode")]
pub mod debug_check {
    use super::*;

    // Front canary lives in FreeBlock's padding dword (block+12).
    #[inline]
    pub unsafe fn write_front_canary(slot: *mut u32) {
        *slot = debug_pat::FRONT_CANARY;
    }
    #[inline]
    pub unsafe fn front_canary_ok(slot: *const u32) -> bool {
        *slot == debug_pat::FRONT_CANARY
    }

    // Rear red zone: everything from user_ptr+user_size to the end of the
    // block.
    #[inline]
    pub unsafe fn fill_rear_red_zone(user_end: *mut u8, zone_bytes: usize) {
        if zone_bytes != 0 {
            core::ptr::write_bytes(user_end, debug_pat::RED_ZONE, zone_bytes);
        }
    }
    #[inline]
    pub unsafe fn rear_red_zone_ok(user_end: *const u8, zone_bytes: usize) -> bool {
        let p = user_end;
        for i in 0..zone_bytes {
            if *p.add(i) != debug_pat::RED_ZONE {
                return false;
            }
        }
        true
    }

    const K_POISON_CHECK_BYTES: usize = 256; // per-end sample size for huge blocks

    // Poison a freed user region (bounded fill to stay usable on huge blocks).
    pub unsafe fn poison_freed(user: *mut u8, bytes: usize) {
        if bytes <= 2 * K_POISON_CHECK_BYTES {
            core::ptr::write_bytes(user, debug_pat::POISON_FREE, bytes);
        } else {
            // Poison head & tail only: keeps debug mode usable on multi-MB
            // blocks while still catching off-by-one UAF writes at both ends.
            core::ptr::write_bytes(user, debug_pat::POISON_FREE, K_POISON_CHECK_BYTES);
            core::ptr::write_bytes(
                user.add(bytes - K_POISON_CHECK_BYTES),
                debug_pat::POISON_FREE,
                K_POISON_CHECK_BYTES,
            );
        }
    }

    // Verify poison; returns false if any checked byte changed (UAF write).
    pub unsafe fn poison_intact(user: *const u8, bytes: usize) -> bool {
        let n = bytes.min(K_POISON_CHECK_BYTES);
        for i in 0..n {
            if *user.add(i) != debug_pat::POISON_FREE {
                return false;
            }
        }
        if bytes > 2 * K_POISON_CHECK_BYTES {
            for i in bytes - K_POISON_CHECK_BYTES..bytes {
                if *user.add(i) != debug_pat::POISON_FREE {
                    return false;
                }
            }
        }
        true
    }
}

// ===========================================================================
// Leak dump entry
// ===========================================================================
pub fn fast_dump_leaks_impl() {
    #[cfg(feature = "debug-mode")]
    registry().dump_leaks();
    #[cfg(not(feature = "debug-mode"))]
    {
        use std::io::Write;
        let _ = std::io::stderr().write_all(
            b"[FastAlloc] leak dump requested but the debug-mode feature is not enabled;\n\
              [FastAlloc] rebuild with --features debug-mode for exact leak tracking.\n",
        );
    }
}

// Keep an AtomicU32 import anchor for parity with the C++ TU layout.
#[allow(unused_imports)]
use AtomicU32 as _AtomicU32Anchor;
