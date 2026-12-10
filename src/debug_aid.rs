//! Port of `src/debug_aid.h` + `src/debug_aid.cpp`.
//!
//! Allocation registry, canary helpers, logging, statistics, leak dump and
//! violation reporting. Everything here is either compiled out (release) or
//! explicitly gated at runtime. Release builds pay zero cost.

#![allow(dead_code)]

use core::ffi::c_void;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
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

    pub static G_LOG_LEVEL: AtomicI32 = AtomicI32::new(-1); // -1 = uninitialized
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

    pub fn log_set_level(level: LogLevel) {
        G_LOG_LEVEL.store(level as i32, Ordering::Relaxed);
    }

    pub fn log_get_level() -> LogLevel {
        let mut v = G_LOG_LEVEL.load(Ordering::Relaxed);
        if v < 0 {
            v = initial_log_level();
            G_LOG_LEVEL.store(v, Ordering::Relaxed);
        }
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
        let mut current = G_LOG_LEVEL.load(Ordering::Relaxed);
        if current < 0 {
            current = initial_log_level();
            G_LOG_LEVEL.store(current, Ordering::Relaxed);
        }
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
    /// when the level is compiled in but disabled at runtime).
    pub fn log_enabled(level: LogLevel) -> bool {
        let mut current = G_LOG_LEVEL.load(Ordering::Relaxed);
        if current < 0 {
            current = initial_log_level();
        }
        (level as i32) <= current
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

    // Sanity ceiling for peak ratcheting: batched cross-thread flushes can
    // apply a free batch before the matching alloc batch lands, transiently
    // wrapping the running counters. A wrapped snapshot is ~SIZE_MAX and must
    // never ratchet a peak; anything above 2^63 is not a plausible live-set
    // reading.
    const K_PEAK_SANITY_CEILING: usize = 1usize << 63;

    fn bump_live(n: u64, bytes: usize) {
        G_LIVE_BLOCKS.fetch_add(n as usize, Ordering::Relaxed);
        G_LIVE_BYTES.fetch_add(bytes, Ordering::Relaxed);
        let b = G_LIVE_BLOCKS.load(Ordering::Relaxed);
        let by = G_LIVE_BYTES.load(Ordering::Relaxed);
        if b < K_PEAK_SANITY_CEILING {
            let mut pb = G_PEAK_LIVE_BLOCKS.load(Ordering::Relaxed);
            while b > pb {
                match G_PEAK_LIVE_BLOCKS.compare_exchange_weak(
                    pb,
                    b,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(cur) => pb = cur,
                }
            }
        }
        if by < K_PEAK_SANITY_CEILING {
            let mut pby = G_PEAK_LIVE_BYTES.load(Ordering::Relaxed);
            while by > pby {
                match G_PEAK_LIVE_BYTES.compare_exchange_weak(
                    pby,
                    by,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(cur) => pby = cur,
                }
            }
        }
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
        out.small_allocs = G_SMALL_ALLOCS.load(Ordering::Relaxed);
        out.small_frees = G_SMALL_FREES.load(Ordering::Relaxed);
        out.large_allocs = G_LARGE_ALLOCS.load(Ordering::Relaxed);
        out.large_frees = G_LARGE_FREES.load(Ordering::Relaxed);
        out.reallocs = G_REALLOCS.load(Ordering::Relaxed);
        out.current_live_blocks = G_LIVE_BLOCKS.load(Ordering::Relaxed);
        out.current_live_bytes = G_LIVE_BYTES.load(Ordering::Relaxed);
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
        #[cfg(feature = "debug-mode")]
        {
            // Registry values are exact - prefer them over the approximate
            // atomics.
            out.current_live_blocks = registry().live_count();
            out.current_live_bytes = registry().live_bytes();
        }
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

    pub fn live_count(&self) -> usize {
        let mut n = 0;
        for s in &self.shards {
            n += s.lock().unwrap_or_else(|e| e.into_inner()).count;
        }
        n
    }

    pub fn live_bytes(&self) -> usize {
        let mut n = 0;
        for s in &self.shards {
            n += s.lock().unwrap_or_else(|e| e.into_inner()).live_bytes;
        }
        n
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

    pub fn reset_for_testing(&self) {
        for s in &self.shards {
            let mut s = s.lock().unwrap_or_else(|e| e.into_inner());
            if !s.table.is_null() {
                unsafe {
                    core::ptr::write_bytes(s.table, 0, s.capacity);
                }
            }
            s.count = 0;
            s.tombstones = 0;
            s.live_bytes = 0;
        }
        self.sequence.store(0, Ordering::Relaxed);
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
