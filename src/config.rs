//! Port of `src/fast_alloc_config.h`.
//!
//! Configuration constants, size-class math, the heap address range and the
//! plausibility predicates, the large-allocation header, and the debug
//! pattern values. Only the language changes; every constant and every
//! algorithm matches the C++ original, apart from one addition of the port:
//! the record of the pages the allocator holds (recorded heap pages, below).

use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

// Configuration constants for the allocator ---------------------------------
// Kept for header parity with the C++ (the runtime queries the real page
// size; small builds of the port never read this constant).
#[allow(dead_code)]
pub const PAGE_SIZE: usize = 4096; // Minimum/typical OS page size (fallback).
                                   // Runtime page size is queried from os_memory::page_size().
pub const MAX_SLAB_SIZE: usize = 8192; // Allocations above this bypass TLS/Slabs
pub const ALIGNMENT: usize = 16; // 16-byte alignment
pub const USER_OFFSET: usize = 16; // Block header in front of the user data
pub const MAX_ALIGNMENT: usize = 4096; // Largest alignment fast_aligned_alloc provides

// Effective maximum request size served by the slab path
#[allow(dead_code)] // the runtime path calls max_small_request() instead
pub const MAX_SMALL_REQUEST: usize = MAX_SLAB_SIZE - USER_OFFSET; // 8176

// Lowest address at which the operating system maps memory for a process.
pub const K_LOWEST_MAPPED_ADDRESS: usize = 0x10000;

// Highest address at which a program's own objects are found on the supported
// platforms (the low 128 TB of the address space).
pub const K_HIGHEST_USER_OBJECT_ADDRESS: usize = 1usize << 47;

// Number of size classes: 16, 32, ..., 8192 = 512 classes
pub const NUM_SIZE_CLASSES: usize = MAX_SLAB_SIZE / ALIGNMENT;

// Map requested size to size class index (0-based)
#[inline]
pub fn size_to_class_index(size: usize) -> usize {
    if size == 0 {
        0
    } else {
        (size - 1) >> 4
    }
}

// Map class index back to actual block size
#[inline]
pub fn class_index_to_size(index: usize) -> usize {
    (index + 1) * ALIGNMENT
}

// ---------------------------------------------------------------------------
// Debug sizing helpers.
//
// In DEBUG builds every block reserves RED_ZONE_RESERVE tail bytes so the
// rear red zone is NEVER empty (see the C++ original for the rationale).
// ---------------------------------------------------------------------------
#[cfg(feature = "debug-mode")]
pub const RED_ZONE_RESERVE: usize = 8;

#[cfg(feature = "debug-mode")]
#[inline]
pub fn request_to_class(size: usize) -> usize {
    size_to_class_index(size + USER_OFFSET + RED_ZONE_RESERVE)
}
#[cfg(not(feature = "debug-mode"))]
#[inline]
pub fn request_to_class(size: usize) -> usize {
    size_to_class_index(size + USER_OFFSET)
}

#[cfg(feature = "debug-mode")]
#[inline]
pub fn usable_size(class_index: usize) -> usize {
    class_index_to_size(class_index) - USER_OFFSET - RED_ZONE_RESERVE
}
#[cfg(not(feature = "debug-mode"))]
#[inline]
pub fn usable_size(class_index: usize) -> usize {
    class_index_to_size(class_index) - USER_OFFSET
}

#[cfg(feature = "debug-mode")]
#[inline]
pub fn max_small_request() -> usize {
    MAX_SLAB_SIZE - USER_OFFSET - RED_ZONE_RESERVE
}
#[cfg(not(feature = "debug-mode"))]
#[inline]
pub fn max_small_request() -> usize {
    MAX_SLAB_SIZE - USER_OFFSET
}

pub const fn compute_cache_limits() -> [u32; NUM_SIZE_CLASSES] {
    let mut limits = [0u32; NUM_SIZE_CLASSES];
    let mut i = 0;
    while i < NUM_SIZE_CLASSES {
        let size = (i + 1) * ALIGNMENT;
        limits[i] = if size <= 64 {
            16384
        } else if size <= 256 {
            8192
        } else if size <= 1024 {
            4096
        } else if size <= 4096 {
            1024
        } else if size <= 8192 {
            512
        } else {
            128
        };
        i += 1;
    }
    limits
}
pub static CACHE_LIMITS: [u32; NUM_SIZE_CLASSES] = compute_cache_limits();

// Marker carried by LargeAllocHeader::slab while a large block is live. It is
// neither null nor 16-aligned, while every other value that slot can hold (a
// cached span's link to the next entry, or null at the end of a list) is one
// of the two. That is what lets free and realloc tell a live large block from
// a span that has already been returned.
pub const K_LARGE_LIVE_MAGIC: usize = 0xFA578AFA578A0002;

#[repr(C, align(16))]
pub struct LargeAllocHeader {
    // 'slab' holds K_LARGE_LIVE_MAGIC for as long as the block is owned by
    // the user. Once the span is returned the slot is reused for the link of
    // the list the span is parked on (LargeFreeEntry::next / PageNode::next).
    pub slab: *mut c_void,
    pub alloc_size: usize,
}
const _: () = assert!(core::mem::size_of::<LargeAllocHeader>() == 16);

pub const NUM_LARGE_CLASSES: usize = 64;
pub const LARGE_CLASS_BASE: usize = 12; // 4096 bytes (page size)

#[inline]
pub fn large_size_to_class(size: usize) -> usize {
    if size <= (1usize << LARGE_CLASS_BASE) {
        return 0;
    }
    // clz = 63 - __builtin_clzll(size - 1): the bit index of the MSB.
    let msb = 63usize - ((size - 1).leading_zeros() as usize);
    let cls = msb - LARGE_CLASS_BASE + 1;
    if cls < NUM_LARGE_CLASSES {
        cls
    } else {
        NUM_LARGE_CLASSES - 1
    }
}

// ============================================================================
// Debug patterns & magic values (port of namespace debug)
// ============================================================================
#[allow(dead_code)] // consumed only under `debug-mode` (FASTALLOC_DEBUG parity)
pub mod debug_pat {
    pub const FRONT_CANARY: u32 = 0xC8C8C8C8; // written at alloc, checked at free (underflow)
    pub const SLAB_MAGIC: u64 = 0x5A8B0D5A8B0D0001; // validates slab provenance
    pub const LARGE_MAGIC: u64 = super::K_LARGE_LIVE_MAGIC as u64; // validates large header
    pub const RED_ZONE: u8 = 0xBB; // rear red-zone fill (overflow)
    pub const POISON_FREE: u8 = 0xDD; // freed-block fill (UAF write detection)
    pub const FRESH: u8 = 0xCD; // never-touched block fill
}

// ============================================================================
// Heap address range
// ============================================================================
// [floor, ceiling) covers every mapping the allocator has ever obtained from
// the operating system, and nothing it hands out lies outside it. The range
// starts out empty and only grows: allocate_pages and the moving mremap of a
// large realloc extend it (note_heap_mapping) before the new memory is used.
pub struct HeapAddressRange {
    pub floor: AtomicUsize,
    pub ceiling: AtomicUsize,
}
pub static HEAP_ADDRESS_RANGE: HeapAddressRange = HeapAddressRange {
    floor: AtomicUsize::new(!0usize),
    ceiling: AtomicUsize::new(0),
};

// Records that [base, base + size) came from the operating system. Has to
// run before any pointer into the range is handed out or validated.
pub fn note_heap_mapping(base: *const c_void, size: usize) {
    let begin = base as usize;
    let end = begin.wrapping_add(size);
    let mut seen = HEAP_ADDRESS_RANGE.floor.load(Ordering::Relaxed);
    while begin < seen {
        match HEAP_ADDRESS_RANGE.floor.compare_exchange_weak(
            seen,
            begin,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(cur) => seen = cur,
        }
    }
    let mut seen = HEAP_ADDRESS_RANGE.ceiling.load(Ordering::Relaxed);
    while end > seen {
        match HEAP_ADDRESS_RANGE.ceiling.compare_exchange_weak(
            seen,
            end,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(cur) => seen = cur,
        }
    }
    mark_heap_pages(begin, size, true);
}

// ============================================================================
// Recorded heap pages
// ============================================================================
// The range above also covers every mapping that lies between two of the
// allocator's own ones: thread stacks, libraries, the C library's heap. A
// pointer into one of them passes is_plausible_user_ptr although no block can
// live there, and the free path would read a block header through it. The
// table below records, per 4 KiB page, which pages the allocator holds. It is
// a two-level bitmap: HEAP_PAGE_REGIONS has one entry per 4 GiB of address
// space and names the bitmap of that region, one bit per page. The bitmaps
// come from a fixed pool, so recording never allocates. A page the table
// cannot judge counts as the allocator's and the range decides alone, as it
// did before the table existed: that is so above 48 bits of address, and in
// regions without a bitmap once the pool is used up.
// (Not part of the C++ original; see PORTING_NOTES.md.)
const K_HEAP_PAGE_SHIFT: u32 = 12; // 4 KiB: the smallest page an operating system hands out
const K_HEAP_REGION_PAGES: usize = 1 << 20; // 4 GiB / 4 KiB
const K_HEAP_REGION_WORDS: usize = K_HEAP_REGION_PAGES / 64;
const K_HEAP_REGION_ENTRIES: usize = 1 << 16; // one per 4 GiB below 2^48
const K_HEAP_REGION_BITMAPS: usize = 8; // a ninth 4 GiB region is judged by range

struct HeapPageBitmap {
    words: [AtomicU64; K_HEAP_REGION_WORDS],
}

// Region entry: 0 while the region has no bitmap, otherwise the bitmap's
// number plus one.
static HEAP_PAGE_REGIONS: [AtomicUsize; K_HEAP_REGION_ENTRIES] =
    [const { AtomicUsize::new(0) }; K_HEAP_REGION_ENTRIES];
static HEAP_PAGE_BITMAPS: [HeapPageBitmap; K_HEAP_REGION_BITMAPS] = [const {
    HeapPageBitmap {
        words: [const { AtomicU64::new(0) }; K_HEAP_REGION_WORDS],
    }
}; K_HEAP_REGION_BITMAPS];
// Bitmaps handed out so far. It passes the size of the pool once a region
// could not be recorded, which is what tells a lookup that an unrecorded
// region may hold allocator memory.
static HEAP_PAGE_BITMAPS_USED: AtomicUsize = AtomicUsize::new(0);
// Held only while a region that has no bitmap yet is given one.
static HEAP_PAGE_BITMAP_LOCK: AtomicBool = AtomicBool::new(false);

// The bitmap of the 4 GiB region `region`, or None when the pool is used up
// and the region has none.
fn heap_page_bitmap(region: usize) -> Option<&'static HeapPageBitmap> {
    if region >= K_HEAP_REGION_ENTRIES {
        return None;
    }
    let slot = HEAP_PAGE_REGIONS[region].load(Ordering::Acquire);
    if slot != 0 {
        return Some(&HEAP_PAGE_BITMAPS[slot - 1]);
    }
    // First mapping in this region. Threads mapping into it at the same time
    // take its bitmap one after the other, so that the region ends up with
    // exactly one.
    let mut spins = 0u32;
    while HEAP_PAGE_BITMAP_LOCK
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
    let slot = HEAP_PAGE_REGIONS[region].load(Ordering::Acquire);
    let bitmap = match slot {
        0 => {
            let claimed = HEAP_PAGE_BITMAPS_USED.fetch_add(1, Ordering::Relaxed);
            if claimed < K_HEAP_REGION_BITMAPS {
                HEAP_PAGE_REGIONS[region].store(claimed + 1, Ordering::Release);
                Some(&HEAP_PAGE_BITMAPS[claimed])
            } else {
                None
            }
        }
        slot => Some(&HEAP_PAGE_BITMAPS[slot - 1]),
    };
    HEAP_PAGE_BITMAP_LOCK.store(false, Ordering::Release);
    bitmap
}

// Sets or clears the bit of every 4 KiB page that overlaps
// [begin, begin + size).
fn mark_heap_pages(begin: usize, size: usize, set: bool) {
    let Some(end) = begin.checked_add(size) else {
        return;
    };
    if end <= begin {
        return;
    }
    let mut page = begin >> K_HEAP_PAGE_SHIFT;
    let last = (end - 1) >> K_HEAP_PAGE_SHIFT;
    while page <= last {
        let region = page / K_HEAP_REGION_PAGES;
        let stop = last.min((region + 1) * K_HEAP_REGION_PAGES - 1);
        if let Some(bitmap) = heap_page_bitmap(region) {
            let first = page & (K_HEAP_REGION_PAGES - 1);
            let last = stop & (K_HEAP_REGION_PAGES - 1);
            let first_mask = !0u64 << (first & 63);
            let last_mask = !0u64 >> (63 - (last & 63));
            let first_word = first >> 6;
            let last_word = last >> 6;
            for (i, word) in bitmap.words[first_word..=last_word].iter().enumerate() {
                let mut mask = !0u64;
                if i == 0 {
                    mask &= first_mask;
                }
                if first_word + i == last_word {
                    mask &= last_mask;
                }
                if set {
                    word.fetch_or(mask, Ordering::Relaxed);
                } else {
                    word.fetch_and(!mask, Ordering::Relaxed);
                }
            }
        }
        page = stop + 1;
    }
}

// Whether the page holding `addr` is recorded as the allocator's.
#[inline]
fn heap_page_recorded(addr: usize) -> bool {
    if addr >> 48 != 0 {
        return true; // beyond the table's reach: the range decides
    }
    let slot = HEAP_PAGE_REGIONS[addr >> 32].load(Ordering::Acquire);
    if slot == 0 {
        return HEAP_PAGE_BITMAPS_USED.load(Ordering::Acquire) > K_HEAP_REGION_BITMAPS;
    }
    let page = (addr >> K_HEAP_PAGE_SHIFT) & (K_HEAP_REGION_PAGES - 1);
    let bit = 1u64 << (page & 63);
    HEAP_PAGE_BITMAPS[slot - 1].words[page >> 6].load(Ordering::Relaxed) & bit != 0
}

// Records that [base, base + size) went back to the operating system. A
// pointer into it is not the allocator's from then on, unless the range is
// mapped again later (note_heap_mapping). Called before the memory is
// released: once it is, the operating system may hand the same pages to
// anyone. The first page of a returned span is left out where os_memory
// keeps it mapped as a zero page, so that stale pointers can still be judged.
pub fn forget_heap_mapping(base: *const c_void, size: usize) {
    mark_heap_pages(base as usize, size, false);
}

#[inline]
pub fn heap_address_floor() -> usize {
    HEAP_ADDRESS_RANGE.floor.load(Ordering::Relaxed)
}

#[inline]
pub fn heap_address_ceiling() -> usize {
    HEAP_ADDRESS_RANGE.ceiling.load(Ordering::Relaxed)
}

// Validates whether an address lies in the memory this allocator holds:
// inside the address range recorded above, and 16-byte aligned. An address
// that fails is not the allocator's, and nothing is read through it.
#[inline]
pub fn is_plausible_heap_ptr(p: *const c_void) -> bool {
    let v = p as usize;
    v >= heap_address_floor() && v < heap_address_ceiling() && (v & 0xF) == 0
}

// Validates whether a pointer can be a FastAlloc user pointer: it passes
// is_plausible_heap_ptr, and so does the address USER_OFFSET bytes in front
// of it, where its block header lies. A mapping always begins with a header,
// never with user data.
#[inline]
pub fn is_plausible_user_ptr(p: *const c_void) -> bool {
    let v = p as usize;
    // The floor starts at usize::MAX before the first mapping is noted, so
    // the +USER_OFFSET wraps exactly as in the C++ (defined unsigned
    // wrap); Rust dev builds would panic on a plain add here.
    v >= heap_address_floor().wrapping_add(USER_OFFSET)
        && v < heap_address_ceiling()
        && (v & 0xF) == 0
}

// Validates whether a pointer is the allocator's, page by page: it passes
// is_plausible_user_ptr, and both it and the header USER_OFFSET bytes in
// front of it lie in pages the allocator holds (recorded heap pages, above).
// Nothing is read through a pointer that fails here, so it is the check in
// front of every header read that a caller's pointer leads to.
#[inline]
pub fn is_recorded_user_ptr(p: *const c_void) -> bool {
    if !is_plausible_user_ptr(p) {
        return false;
    }
    let v = p as usize;
    let header = v - USER_OFFSET;
    heap_page_recorded(v) && (header >> 12 == v >> 12 || heap_page_recorded(header))
}
