//! Port of `src/os_memory.cpp` (+ `os_memory.h`).
//!
//! Platform model
//! --------------
//! Linux  : mmap/munmap/madvise. munmap frees EXACTLY the [ptr, size) range,
//!          so interior sub-spans can be freed independently and safely.
//!          Small spans additionally ride the 4 MB chunk pool below.
//! Windows: VirtualAlloc/VirtualFree behind a reservation registry
//!          (VirtualFree(p, 0, MEM_RELEASE) frees the WHOLE reservation and
//!          fails on interior addresses, so every reservation is tracked and
//!          released only when its last live span goes away).
//!
//! Header pages of released spans: a free or a realloc reads the block header
//! in front of the pointer before it decides anything. For a pointer into a
//! span that was already given back, that read would hit unmapped memory and
//! fault. The first page of every span released here therefore stays mapped
//! as a fresh zero page - no resident memory until read - for the most
//! recent KEPT_HEADER_PAGE_LIMIT releases.
//!
//! FASTALLOC_WINVA_EMULATION equivalent (cargo feature `winva-emulation`,
//! Linux-only test tool): runs the exact reservation-registry code with
//! mmap/mprotect/munmap simulating Windows VirtualAlloc/VirtualFree
//! semantics.

#![allow(dead_code)]

use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::OnceLock;

use crate::config::note_heap_mapping;

pub const KEPT_HEADER_PAGE_LIMIT: usize = 1024;

// ---------------------------------------------------------------------------
// OS page size (queried once)
// ---------------------------------------------------------------------------
pub fn page_size() -> usize {
    static PAGE: OnceLock<usize> = OnceLock::new();
    *PAGE.get_or_init(|| {
        #[cfg(windows)]
        unsafe {
            let mut info: winva::SystemInfo = core::mem::zeroed();
            winva::GetSystemInfo(&mut info);
            let s = info.page_size as usize;
            if s > 0 {
                s
            } else {
                4096
            }
        }
        #[cfg(not(windows))]
        {
            let s = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            if s > 0 {
                s as usize
            } else {
                4096
            }
        }
    })
}

// ---------------------------------------------------------------------------
// Header pages of released spans (see the module doc).
// ---------------------------------------------------------------------------
static KEPT_HEADER_PAGES: [AtomicUsize; KEPT_HEADER_PAGE_LIMIT] =
    [const { AtomicUsize::new(0) }; KEPT_HEADER_PAGE_LIMIT];
static KEPT_HEADER_NEXT: AtomicUsize = AtomicUsize::new(0);
static KEPT_HEADER_COUNT: AtomicUsize = AtomicUsize::new(0);
static KEPT_HEADER_LOCK: AtomicBool = AtomicBool::new(false);

fn release_kept_header_page(page: *mut u8) {
    #[cfg(windows)]
    unsafe {
        // VirtualFree(page, 0, MEM_RELEASE): the kept page was recommitted
        // as its own one-page reservation (WinOps::recommit), so releasing it
        // whole is exactly right.
        winva::WinOps::release(page);
    }
    #[cfg(not(windows))]
    unsafe {
        libc::munmap(page.cast::<c_void>(), page_size());
    }
}

// 'page' is the first page of a span that has just been returned to the
// operating system and has been mapped afresh as a zero page.
fn keep_header_page(page: *mut u8) {
    let mut spins = 0u32;
    while KEPT_HEADER_LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        spins += 1;
        if spins > 64 {
            std::thread::yield_now();
            spins = 0;
        } else {
            core::hint::spin_loop();
        }
    }
    let slot = KEPT_HEADER_NEXT.load(Ordering::Relaxed);
    let evicted = KEPT_HEADER_PAGES[slot].load(Ordering::Relaxed) as *mut u8;
    KEPT_HEADER_PAGES[slot].store(page as usize, Ordering::Relaxed);
    let next = if slot + 1 == KEPT_HEADER_PAGE_LIMIT {
        0
    } else {
        slot + 1
    };
    KEPT_HEADER_NEXT.store(next, Ordering::Relaxed);
    if evicted.is_null() {
        KEPT_HEADER_COUNT.fetch_add(1, Ordering::Relaxed);
    }
    KEPT_HEADER_LOCK.store(false, Ordering::Release);
    if !evicted.is_null() {
        release_kept_header_page(evicted);
    }
}

pub fn kept_header_pages() -> usize {
    KEPT_HEADER_COUNT.load(Ordering::Relaxed)
}

#[cfg(all(windows, feature = "winva-emulation"))]
compile_error!("winva-emulation is a Linux test tool; it is not available on Windows");

// ---------------------------------------------------------------------------
// FASTALLOC_WINVA_EMULATION equivalent: cfg gate used across this file.
// ---------------------------------------------------------------------------
#[cfg(any(windows, feature = "winva-emulation"))]
const WINVA_PATH: bool = true;
#[cfg(not(any(windows, feature = "winva-emulation")))]
const WINVA_PATH: bool = false;

#[cfg(not(any(windows, feature = "winva-emulation")))]
// Returns a directly mapped span to the operating system. Everything past
// the first page is unmapped; the first page itself never leaves this
// process, so replacing it with a zero page cannot race with anyone.
unsafe fn return_span_keeping_header_page(ptr: *mut u8, size: usize) {
    let page = page_size();
    if size > page {
        libc::munmap(ptr.add(page).cast::<c_void>(), size - page);
    }
    let p = libc::mmap(
        ptr.cast::<c_void>(),
        page,
        libc::PROT_READ | libc::PROT_WRITE,
        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
        -1,
        0,
    );
    if p == ptr.cast::<c_void>() {
        keep_header_page(ptr);
    }
}

// ===========================================================================
// Span pool (Linux): THP-friendly slab/span backing
// ---------------------------------------------------------------------------
// One mapping per slab would give a churn workload with a ~50 MB live set
// hundreds of separate small VMAs, which transparent huge pages cannot
// collapse. All spans <= kMaxPooledSpan (2 MB) are therefore carved
// bump-style from 4 MB chunks. "Freeing" a pooled span is
// madvise(MADV_DONTNEED) (drops the resident pages, keeps the mapping).
// Realloc never mremap's a pooled span (see fast_realloc).
// ===========================================================================
#[cfg(not(any(windows, feature = "winva-emulation")))]
mod span_pool {
    use super::*;
    use core::cell::UnsafeCell;

    const CHUNK_SIZE: usize = 4 * 1024 * 1024; // per-chunk mapping
    const MAX_POOLED_SPAN: usize = 2 * 1024 * 1024; // <= page-cache span cap
    const MAX_CHUNKS: usize = 64; // 256 MB address-space cap

    #[derive(Clone, Copy)]
    struct Chunk {
        base: *mut u8,
        bump: *mut u8,  // next carve position (page-aligned)
        limit: *mut u8, // base + CHUNK_SIZE
    }

    struct SpanPool {
        lock: AtomicBool,
        chunks: UnsafeCell<[Chunk; MAX_CHUNKS]>,
        count: AtomicUsize,
    }
    unsafe impl Sync for SpanPool {}

    static POOL: SpanPool = SpanPool {
        lock: AtomicBool::new(false),
        chunks: UnsafeCell::new(
            [const {
                Chunk {
                    base: core::ptr::null_mut(),
                    bump: core::ptr::null_mut(),
                    limit: core::ptr::null_mut(),
                }
            }; MAX_CHUNKS],
        ),
        count: AtomicUsize::new(0),
    };

    static POOL_INIT: OnceLock<()> = OnceLock::new();
    fn pool() -> &'static SpanPool {
        POOL_INIT.get_or_init(|| ());
        &POOL
    }

    impl SpanPool {
        // size is page-aligned and <= MAX_POOLED_SPAN.
        unsafe fn carve(&self, size: usize) -> *mut u8 {
            let mut spins = 0u32;
            while self
                .lock
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
            {
                spins += 1;
                if spins > 64 {
                    std::thread::yield_now();
                    spins = 0;
                } else {
                    core::hint::spin_loop();
                }
            }
            let mut result: *mut u8 = core::ptr::null_mut();
            let chunks = self.chunks.get();
            let n = self.count.load(Ordering::Relaxed);
            for i in 0..n {
                let c = &mut (*chunks)[i];
                let bump = c.bump;
                let end = bump.add(size);
                if end <= c.limit {
                    result = bump;
                    c.bump = end;
                    break;
                }
            }
            if result.is_null() && n < MAX_CHUNKS {
                let base = libc::mmap(
                    core::ptr::null_mut(),
                    CHUNK_SIZE,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                ) as *mut u8;
                if base as isize != -1 {
                    let c = &mut (*chunks)[n];
                    c.base = base;
                    c.bump = base.add(size);
                    c.limit = base.add(CHUNK_SIZE);
                    // Release-publish the chunk record, then make it visible
                    // to lock-free contains() readers via the acquire load.
                    self.count.fetch_add(1, Ordering::Release);
                    result = base;
                }
            }
            self.lock.store(false, Ordering::Release);
            result // may be null -> caller falls back to direct mmap
        }

        // Lock-free read is safe: chunk base/limit are immutable after
        // publication; 'count' is release-incremented in carve and
        // acquire-loaded here, which orders the record fields.
        fn contains(&self, ptr: *mut u8) -> bool {
            let n = self.count.load(Ordering::Acquire);
            let chunks = unsafe { &*self.chunks.get() };
            for i in 0..n {
                let c = &chunks[i];
                if ptr >= c.base && ptr < c.limit {
                    return true;
                }
            }
            false
        }
    }

    #[inline]
    fn is_pooled_span_size(size: usize) -> bool {
        size != 0 && size <= MAX_POOLED_SPAN && size % page_size() == 0
    }

    pub fn is_pool_backed(ptr: *mut u8) -> bool {
        !ptr.is_null() && pool().contains(ptr)
    }

    pub unsafe fn try_carve(size: usize) -> *mut u8 {
        if is_pooled_span_size(size) {
            return pool().carve(size);
        }
        core::ptr::null_mut()
    }

    // Pooled span: drop the resident pages, keep the mapping. Zero-fill on
    // next touch preserves fresh-block semantics (debug checks accept 0x00).
    // No munmap -> no VMA split, chunk stays THP-collapsible.
    pub unsafe fn release_if_pooled(ptr: *mut u8, size: usize) -> bool {
        if is_pooled_span_size(size) && pool().contains(ptr) {
            libc::madvise(ptr.cast::<c_void>(), size, libc::MADV_DONTNEED);
            return true;
        }
        false
    }
}

// ===========================================================================
// Windows (and winva-emulation) FFI + reservation registry
// ===========================================================================
#[cfg(any(windows, feature = "winva-emulation"))]
mod winva {
    use super::*;
    use std::sync::Mutex;

    // ------------------------------------------------------------------
    // Syscall shim layer: real Windows, or mmap emulation on Linux.
    // ------------------------------------------------------------------
    #[cfg(windows)]
    pub type NativeDWORD = u32;

    #[cfg(windows)]
    #[repr(C)]
    pub struct SystemInfo {
        pub processor_arch: u16,
        pub page_size: u32,
        pub min_app_address: *mut c_void,
        pub max_app_address: *mut c_void,
        pub active_processor_mask: *mut c_void,
        pub number_of_processors: u32,
        pub processor_type: u32,
        pub processor_level: u16,
        pub processor_revision: u16,
    }

    #[cfg(windows)]
    #[allow(non_snake_case, non_upper_case_globals)]
    mod ffi {
        use super::*;
        pub const MEM_COMMIT: u32 = 0x1000;
        pub const MEM_RESERVE: u32 = 0x2000;
        pub const MEM_DECOMMIT: u32 = 0x4000;
        pub const MEM_RELEASE: u32 = 0x8000;
        pub const PAGE_READWRITE: u32 = 0x04;

        extern "system" {
            pub fn VirtualAlloc(
                addr: *mut c_void,
                size: usize,
                alloc_type: u32,
                protect: u32,
            ) -> *mut c_void;
            pub fn VirtualFree(addr: *mut c_void, size: usize, free_type: u32) -> i32;
            pub fn GetSystemInfo(info: *mut SystemInfo);
            pub fn FlsAlloc(cb: Option<unsafe extern "system" fn(*mut c_void)>) -> u32;
            pub fn FlsGetValue(index: u32) -> *mut c_void;
            pub fn FlsSetValue(index: u32, data: *mut c_void) -> i32;
            pub fn GetCurrentThreadId() -> u32;
            pub fn _set_errno(value: i32);
        }
    }

    // The FLS/GetCurrentThreadId/_set_errno declarations in ffi are kept for
    // parity with the C++ os layer; tls_cache.rs declares its own FLS FFI (it
    // never reaches through this module), so only GetSystemInfo is
    // re-exported - the page-size query above is the sole consumer.
    #[cfg(windows)]
    pub use ffi::GetSystemInfo;

    #[cfg(windows)]
    pub const FLS_OUT_OF_INDEXES: u32 = 0xFFFF_FFFF;

    pub struct WinOps;

    impl WinOps {
        #[cfg(windows)]
        pub unsafe fn reserve(size: usize) -> *mut u8 {
            ffi::VirtualAlloc(
                core::ptr::null_mut(),
                size,
                ffi::MEM_COMMIT | ffi::MEM_RESERVE,
                ffi::PAGE_READWRITE,
            ) as *mut u8
        }
        #[cfg(not(windows))]
        pub unsafe fn reserve(size: usize) -> *mut u8 {
            let p = libc::mmap(
                core::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            if p as isize == -1 {
                core::ptr::null_mut()
            } else {
                p as *mut u8
            }
        }

        #[cfg(windows)]
        pub unsafe fn decommit(ptr: *mut u8, size: usize) -> bool {
            ffi::VirtualFree(ptr.cast::<c_void>(), size, ffi::MEM_DECOMMIT) != 0
        }
        // Linux emulation: decommitted pages become PROT_NONE; a later touch
        // faults exactly like a decommitted Windows page would.
        #[cfg(not(windows))]
        pub unsafe fn decommit(ptr: *mut u8, size: usize) -> bool {
            libc::mprotect(ptr.cast::<c_void>(), size, libc::PROT_NONE) == 0
        }

        #[cfg(windows)]
        pub unsafe fn release(base: *mut u8) -> bool {
            ffi::VirtualFree(base.cast::<c_void>(), 0, ffi::MEM_RELEASE) != 0
        }
        #[cfg(not(windows))]
        pub unsafe fn release(_base: *mut u8) -> bool {
            true // region munmap handled by the registry
        }

        // Maps a zero page at the base of a reservation that was just
        // released. Returns false when another allocation has taken the
        // address meanwhile.
        #[cfg(windows)]
        pub unsafe fn recommit(base: *mut u8) -> bool {
            ffi::VirtualAlloc(
                base.cast::<c_void>(),
                page_size(),
                ffi::MEM_COMMIT | ffi::MEM_RESERVE,
                ffi::PAGE_READWRITE,
            ) == base.cast::<c_void>()
        }
        #[cfg(not(windows))]
        pub unsafe fn recommit(base: *mut u8) -> bool {
            let fixed = if cfg!(target_os = "linux") {
                libc::MAP_FIXED_NOREPLACE
            } else {
                libc::MAP_FIXED
            };
            libc::mmap(
                base.cast::<c_void>(),
                page_size(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | fixed,
                -1,
                0,
            ) == base.cast::<c_void>()
        }
    }

    // ------------------------------------------------------------------
    // Reservation registry storage: malloc-backed (never through FastAlloc
    // itself, which would re-enter it on the same thread).
    // ------------------------------------------------------------------
    #[derive(Clone, Copy)]
    struct WinRegion {
        base: *mut u8,
        size: usize, // full reservation bytes
        live: usize, // bytes not yet decommitted/released
    }

    // A sorted (by base) vec of regions over the C library heap: never the
    // global Rust allocator (re-entrancy hazard), never FastAlloc.
    struct RegionVec {
        ptr: *mut WinRegion,
        len: usize,
        cap: usize,
    }
    unsafe impl Send for RegionVec {}

    impl RegionVec {
        const fn empty() -> Self {
            RegionVec {
                ptr: core::ptr::null_mut(),
                len: 0,
                cap: 0,
            }
        }
        unsafe fn ensure(&mut self, need: usize) -> bool {
            if need <= self.cap {
                return true;
            }
            let mut new_cap = if self.cap == 0 { 16 } else { self.cap };
            while new_cap < need {
                new_cap = new_cap.checked_mul(2).unwrap_or(usize::MAX / 2 + 1);
            }
            let bytes = new_cap * core::mem::size_of::<WinRegion>();
            let p = if self.ptr.is_null() {
                libc::malloc(bytes)
            } else {
                libc::realloc(self.ptr.cast::<c_void>(), bytes)
            } as *mut WinRegion;
            if p.is_null() {
                return false;
            }
            self.ptr = p;
            self.cap = new_cap;
            true
        }
        unsafe fn insert_sorted(&mut self, r: WinRegion) -> bool {
            if !self.ensure(self.len + 1) {
                return false;
            }
            let mut lo = 0usize;
            let mut hi = self.len;
            while lo < hi {
                let mid = (lo + hi) / 2;
                if (*self.ptr.add(mid)).base < r.base {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            // shift right
            let arr = self.ptr;
            let mut i = self.len;
            while i > lo {
                *arr.add(i) = *arr.add(i - 1);
                i -= 1;
            }
            *arr.add(lo) = r;
            self.len += 1;
            true
        }
        // index of the region containing [ptr, ptr+size), or None.
        unsafe fn find(&self, ptr: *mut u8, size: usize) -> Option<usize> {
            let mut lo = 0usize;
            let mut hi = self.len;
            while lo < hi {
                let mid = (lo + hi) / 2;
                if (*self.ptr.add(mid)).base <= ptr {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            if lo == 0 {
                return None;
            }
            let idx = lo - 1;
            let r = &*self.ptr.add(idx);
            let end = (ptr as usize).saturating_add(size);
            let rend = (r.base as usize).saturating_add(r.size);
            if ptr >= r.base && end <= rend {
                Some(idx)
            } else {
                None
            }
        }
    }

    struct Registry {
        mu: Mutex<RegionVec>,
    }
    unsafe impl Sync for Registry {}

    static REGISTRY: Registry = Registry {
        mu: Mutex::new(RegionVec::empty()),
    };

    fn reported_once(flag: &AtomicBool) -> bool {
        flag.swap(true, Ordering::Relaxed)
    }

    impl Registry {
        fn report_untracked(which: &str, ptr: *mut u8, size: usize) {
            use std::io::Write;
            static SPAN: AtomicBool = AtomicBool::new(false);
            if !reported_once(&SPAN) {
                let _ = std::io::stderr().write_all(
                    format!(
                        "[fastalloc-winva] {which}: untracked span {ptr:p} (+{size} bytes) - \
                         reservation leaked (unknown span, nothing safe to release).\n"
                    )
                    .as_bytes(),
                );
            }
        }

        pub fn add(base: *mut u8, size: usize) {
            #[allow(unused_mut)]
            let mut g = REGISTRY.mu.lock().unwrap_or_else(|e| e.into_inner());
            unsafe {
                if !g.insert_sorted(WinRegion {
                    base,
                    size,
                    live: size,
                }) {
                    Self::report_untracked("Add-oom", base, size);
                }
            }
        }

        // Free a (possibly interior) span: decommit its pages, release the
        // whole reservation when its last live span is gone.
        pub fn release_span(ptr: *mut u8, size: usize) {
            if ptr.is_null() || size == 0 {
                return;
            }
            #[allow(unused_mut)]
            let mut g = REGISTRY.mu.lock().unwrap_or_else(|e| e.into_inner());
            unsafe {
                let Some(idx) = g.find(ptr, size) else {
                    Self::report_untracked("ReleaseSpan", ptr, size);
                    return;
                };
                // Fast path: full, never-split reservation.
                let (base, size_all, live) = {
                    let r = &*g.ptr.add(idx);
                    (r.base, r.size, r.live)
                };
                if ptr == base && size == size_all && live == size_all {
                    Self::release_region(&mut g, idx);
                    return;
                }
                // Partial span (e.g. a page-cache split tail): decommit
                // exactly these pages; the reservation stays valid.
                if !WinOps::decommit(ptr, size) {
                    return;
                }
                let r = &mut *g.ptr.add(idx);
                r.live = r.live.saturating_sub(size);
                if r.live == 0 {
                    Self::release_region(&mut g, idx);
                }
            }
        }

        // realloc shrink: decommit the tail pages in place; the span head
        // stays committed and the reservation stays tracked.
        pub fn decommit_range(ptr: *mut u8, size: usize) {
            if ptr.is_null() || size == 0 {
                return;
            }
            #[allow(unused_mut)]
            let mut g = REGISTRY.mu.lock().unwrap_or_else(|e| e.into_inner());
            unsafe {
                let Some(idx) = g.find(ptr, size) else {
                    Self::report_untracked("DecommitRange", ptr, size);
                    return;
                };
                if !WinOps::decommit(ptr, size) {
                    return;
                }
                let r = &mut *g.ptr.add(idx);
                r.live = r.live.saturating_sub(size);
                // live == 0 cannot happen here: the caller still holds the
                // span head. (Defensive: if it ever did, the next
                // ReleaseSpan of the head releases the region.)
            }
        }

        unsafe fn release_region(g: &mut RegionVec, idx: usize) {
            let (base, size) = {
                let r = &*g.ptr.add(idx);
                (r.base, r.size)
            };
            #[cfg(windows)]
            let _ = size; // released whole: size only feeds munmap on POSIX
            #[cfg(windows)]
            WinOps::release(base);
            #[cfg(not(windows))]
            libc::munmap(base.cast::<c_void>(), size);
            // Remove idx (shift left).
            for i in idx..g.len - 1 {
                *g.ptr.add(i) = *g.ptr.add(i + 1);
            }
            g.len -= 1;
            // The first page comes back as a zero page so that a pointer
            // into the span can still be judged. Another allocation may have
            // taken the address in between; then the span is simply gone.
            if WinOps::recommit(base) {
                keep_header_page(base);
            }
        }
    }

    pub fn registry_add(base: *mut u8, size: usize) {
        Registry::add(base, size);
    }
    pub fn registry_release_span(ptr: *mut u8, size: usize) {
        Registry::release_span(ptr, size);
    }
    pub fn registry_decommit_range(ptr: *mut u8, size: usize) {
        Registry::decommit_range(ptr, size);
    }
    /// Whether 'ptr' lies inside a reservation that is still tracked (the
    /// diagnostic-exact answer to "is this address ours?"). Used on
    /// already-suspect paths only (never on the alloc/free fast paths),
    /// because it takes the registry lock.
    pub fn registry_contains(ptr: *mut u8) -> bool {
        let g = REGISTRY.mu.lock().unwrap_or_else(|e| e.into_inner());
        unsafe { g.find(ptr, 1).is_some() }
    }
}

// ===========================================================================
// Public entry points (port of class OSMemory)
// ===========================================================================
pub fn allocate_pages(size: usize) -> *mut u8 {
    #[cfg(any(windows, feature = "winva-emulation"))]
    unsafe {
        // One fresh, tracked reservation per allocation.
        let ptr = winva::WinOps::reserve(size);
        if !ptr.is_null() {
            // Recorded before any pointer into the reservation exists.
            note_heap_mapping(ptr.cast::<c_void>(), size);
            winva::registry_add(ptr, size);
        }
        ptr
    }
    #[cfg(not(any(windows, feature = "winva-emulation")))]
    unsafe {
        // Small spans ride the chunk pool (THP + VMA count + no per-slab
        // mmap); oversized requests and pool exhaustion fall back to direct
        // mmap.
        let p = span_pool::try_carve(size);
        if !p.is_null() {
            note_heap_mapping(p.cast::<c_void>(), size);
            return p;
        }
        let ptr = libc::mmap(
            core::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        );
        if ptr as isize == -1 {
            return core::ptr::null_mut();
        }
        // Fresh VA arrived from the kernel.
        note_heap_mapping(ptr, size);
        ptr as *mut u8
    }
}

pub fn free_pages(ptr: *mut u8, size: usize) {
    if ptr.is_null() {
        return;
    }
    #[cfg(any(windows, feature = "winva-emulation"))]
    {
        // Reservation-aware release: decommit the (possibly interior) span,
        // MEM_RELEASE the whole reservation only when its last live span is
        // gone. A blind VirtualFree(ptr, 0, MEM_RELEASE) here either leaks
        // interior sub-spans or wipes still-cached split tails.
        winva::registry_release_span(ptr, size);
    }
    #[cfg(not(any(windows, feature = "winva-emulation")))]
    unsafe {
        if span_pool::release_if_pooled(ptr, size) {
            return;
        }
        return_span_keeping_header_page(ptr, size);
    }
}

// Partial in-place release for the large-realloc shrink path.
pub fn decommit_pages(ptr: *mut u8, size: usize) {
    if ptr.is_null() || size == 0 {
        return;
    }
    #[cfg(any(windows, feature = "winva-emulation"))]
    {
        winva::registry_decommit_range(ptr, size);
    }
    #[cfg(not(any(windows, feature = "winva-emulation")))]
    {
        let _ = (ptr, size); // no-op: other platforms use the copy path
    }
}

#[cfg(not(any(windows, feature = "winva-emulation")))]
pub fn is_pool_backed(ptr: *mut u8) -> bool {
    span_pool::is_pool_backed(ptr)
}
#[cfg(any(windows, feature = "winva-emulation"))]
pub fn is_pool_backed(_ptr: *mut u8) -> bool {
    false
}

/// Whether 'ptr' lies in a span the allocator currently holds: a live
/// reservation on the winva path, a pool chunk or a kept header page on the
/// other platforms. This is the diagnostic-exact answer to "is this
/// address ours?"; unlike the address-envelope check (heap floor/ceiling)
/// it can never be fooled by the program's own memory (thread stacks,
/// statics) interleaving into the envelope, because it consults the span
/// structures themselves. It takes a lock or scans the kept-page table, so
/// it belongs on already-suspect paths (foreign-pointer classification),
/// never on the alloc/free fast paths.
pub fn owns_memory(ptr: *const core::ffi::c_void) -> bool {
    if ptr.is_null() {
        return false;
    }
    #[cfg(any(windows, feature = "winva-emulation"))]
    {
        winva::registry_contains(ptr as *mut u8)
    }
    #[cfg(not(any(windows, feature = "winva-emulation")))]
    {
        let p = ptr as *mut u8;
        if span_pool::is_pool_backed(p) {
            return true;
        }
        // A released span keeps its first page mapped (module doc): a
        // dangling pointer landing there is still the allocator's own
        // memory, not the program's.
        let page = (p as usize) & !(page_size() - 1);
        for slot in 0..KEPT_HEADER_PAGE_LIMIT {
            let kept = KEPT_HEADER_PAGES[slot].load(Ordering::Relaxed);
            if kept != 0 && kept == page {
                return true;
            }
        }
        false
    }
}

pub fn kept_page_limit() -> usize {
    KEPT_HEADER_PAGE_LIMIT
}

// Debug-mode assertion helper used by the page heap (port of the
// FASTALLOC_DEBUG size-alignment checks).
#[cfg(feature = "debug-mode")]
pub fn debug_assert_page_aligned(where_: &str, size: usize) {
    let page = page_size();
    if size == 0 || size % page != 0 {
        crate::debug_aid::violation_fatal_internal(where_, size);
    }
}
