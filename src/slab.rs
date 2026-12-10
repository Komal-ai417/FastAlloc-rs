//! Port of `src/slab.h` + `src/slab.cpp`.
//!
//! FreeBlock: node of the intrusive singly-linked free list. Layout (LP64):
//! slab @0, class_index @8, canary @12, next @16 -> 24 bytes. The user
//! pointer is block + USER_OFFSET (16); user bytes overlap 'next' only.
//! 'slab' / 'class_index' are written when the block is carved and never
//! change afterwards; they stay valid in every list the block visits (slab
//! list, TLS cache, pending MPSC queue), which is what makes the O(1) free
//! path possible.
//!
//! Slab: manages a large chunk of contiguous OS memory, dividing it into
//! fixed-size blocks. RELEASE builds wire blocks lazily (Slab::create only
//! initializes the header; Allocate pops the free list or carves the next
//! virgin block). DEBUG builds wire eagerly and apply the FRESH pattern.

#![allow(dead_code)]

use core::ffi::c_void;
use core::sync::atomic::{AtomicU32, Ordering};

#[allow(unused_imports)] // debug-only names are used only under `debug-mode`
use crate::config::{
    class_index_to_size, debug_pat, is_plausible_heap_ptr, size_to_class_index, ALIGNMENT,
    NUM_SIZE_CLASSES, USER_OFFSET,
};
#[allow(unused_imports)] // the violation machinery is used only under `debug-mode`
use crate::debug_aid::{report_violation, Violation, ViolationInfo};

pub const NUM_ARENAS: usize = 16; // (from global_heap.h; slab checks rely on it)

// ---------------------------------------------------------------------------
// Release-only live/free state stamps, carried in the canary dword.
// Comparing double frees against only the CURRENT freelist head lets a second
// free of any non-head block silently build a freelist cycle (A->B->A) or
// hand one block to two owners. Invariants: a block handed to a user is
// stamped LIVE; freeing requires LIVE and stamps FREE; blocks in any free
// container (TLS bin, MPSC pending queue, slab freelist, virgin) are FREE.
// Both stamps are mixed with a value private to the process.
// ---------------------------------------------------------------------------
pub static STATE_STAMP_KEY: AtomicU32 = AtomicU32::new(0);

// Spreads the few bits that differ between two processes over the whole word.
fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E3779B97F4A7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D049BB133111EB);
    x ^ (x >> 31)
}

pub fn make_state_stamp_key() -> u32 {
    // Nothing here is secret on its own: the clock, the placement of the
    // data segment and the stack and the address of the key itself can all
    // be read by someone who can read memory. Taken together they deny a
    // blind writer a value it could compute; the low bit is set so the key
    // is never the value that means "not made yet".
    let mut on_stack = 0u8;
    let bits = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E3779B97F4A7C15);
    let bits = mix(bits ^ (&STATE_STAMP_KEY as *const AtomicU32 as u64));
    let bits = mix(bits ^ (&mut on_stack as *mut u8 as u64));
    ((bits >> 32) as u32) | 1u32
}

#[inline]
pub fn state_stamp_key() -> u32 {
    let key = STATE_STAMP_KEY.load(Ordering::Relaxed);
    if key == 0 {
        let made = make_state_stamp_key();
        match STATE_STAMP_KEY.compare_exchange(0, made, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => made,
            Err(cur) => cur,
        }
    } else {
        key
    }
}

#[inline]
pub fn block_live_stamp() -> u32 {
    state_stamp_key() ^ 0xF7EE_F7EEu32
}
#[inline]
pub fn block_free_stamp() -> u32 {
    state_stamp_key() ^ 0x5BEE_5BEEu32
}

// ---------------------------------------------------------------------------
// FreeBlock
// ---------------------------------------------------------------------------
#[repr(C)]
pub struct FreeBlock {
    pub slab: *mut Slab,      // Always valid (never overwritten by user data)
    pub class_index: u32,     // Store class index
    pub canary: u32,          // DEBUG front canary; RELEASE live/free state stamp
    pub next: *mut FreeBlock, // Overwritten by user data when allocated!
}
const _: () = assert!(core::mem::size_of::<FreeBlock>() == 24);

// ---------------------------------------------------------------------------
// Slab
// ---------------------------------------------------------------------------
#[repr(C)]
pub struct Slab {
    pub next: *mut Slab, // Intrusive list link between slabs of one class
    pub prev: *mut Slab, // for O(1) removal from that list
    pub free_list: *mut FreeBlock,
    pub block_size: usize,
    pub total_blocks: usize,
    pub free_blocks: usize,
    pub memory_size: usize,
    pub first_block_offset: usize, // offset of block 0 from 'this'
    pub next_new: usize,           // bump cursor: virgin blocks wired so far
    pub arena_index: u32,
    pub class_idx: u32, // cached class index for lazy carving
    pub magic: u64,     // marks the header as that of a slab
}
const _: () = assert!(core::mem::size_of::<Slab>() == 88);

impl Slab {
    /// Formats a raw memory buffer into a Slab. The Slab header is placed at
    /// the beginning of the memory.
    ///
    /// Geometry preconditions (public static entry point - internal callers
    /// always satisfy these, but a foreign/hostile caller must not reach the
    /// division or the eager debug wiring).
    pub unsafe fn create(
        memory: *mut c_void,
        memory_size: usize,
        block_size: usize,
        arena_index: u32,
    ) -> *mut Slab {
        if memory.is_null() || block_size == 0 || block_size < core::mem::size_of::<FreeBlock>() {
            return core::ptr::null_mut();
        }
        if memory_size <= core::mem::size_of::<Slab>()
            || memory_size - core::mem::size_of::<Slab>() < block_size
        {
            return core::ptr::null_mut();
        }

        let slab = memory as *mut Slab;
        (*slab).next = core::ptr::null_mut();
        (*slab).prev = core::ptr::null_mut();
        (*slab).block_size = block_size;
        (*slab).memory_size = memory_size;
        (*slab).arena_index = arena_index;
        (*slab).class_idx = size_to_class_index(block_size) as u32;
        (*slab).magic = debug_pat::SLAB_MAGIC;

        // Determine the offset for user blocks perfectly aligned
        let offset = (core::mem::size_of::<Slab>() + ALIGNMENT - 1) & !(ALIGNMENT - 1);
        if memory_size < offset + block_size {
            return core::ptr::null_mut();
        }

        let available_memory = memory_size - offset;
        (*slab).total_blocks = available_memory / block_size;
        (*slab).free_blocks = (*slab).total_blocks;
        (*slab).free_list = core::ptr::null_mut();
        (*slab).first_block_offset = offset;

        let block_start = (memory as *mut u8).add(offset);

        #[cfg(feature = "debug-mode")]
        {
            // DEBUG: eager full wiring. Iterate backwards so the free list
            // doles out lower addresses first (good for cache locality).
            (*slab).next_new = (*slab).total_blocks; // all blocks pre-wired
            let mut i = (*slab).total_blocks;
            while i > 0 {
                let block = block_start.add((i - 1) * block_size) as *mut FreeBlock;
                (*block).slab = slab;
                (*block).class_index = (*slab).class_idx;
                (*block).next = (*slab).free_list;
                (*slab).free_list = block;
                // Fresh-block pattern for everything the free-list link does
                // not use: the link occupies block+16..24, canary at +12.
                (*block).canary = 0;
                if block_size > core::mem::size_of::<FreeBlock>() {
                    core::ptr::write_bytes(
                        block.add(1) as *mut u8,
                        debug_pat::FRESH,
                        block_size - core::mem::size_of::<FreeBlock>(),
                    );
                }
                i -= 1;
            }
        }
        #[cfg(not(feature = "debug-mode"))]
        {
            // RELEASE: lazy wiring - O(1) creation; blocks are carved (and
            // their headers written) on first allocation. Only the slab
            // header page is touched at creation.
            (*slab).next_new = 0;
            let _ = block_start;
        }

        slab
    }

    /// Why 'node' cannot be the head of this slab's free list. Freelist
    /// links reside in the user area of free blocks, so a write through a
    /// dangling pointer can replace a link; nothing is read through 'node'
    /// before its address is known to lie inside the block area of this slab.
    pub unsafe fn free_list_head_problem(&self, node: *const c_void) -> Option<&'static str> {
        let first = self as *const Slab as usize + self.first_block_offset;
        let at = node as usize;
        if at < first || at - first >= self.total_blocks * self.block_size {
            return Some("the address lies outside the block area of the slab");
        }
        let block = node as *const FreeBlock;
        if !std::ptr::eq((*block).slab, self) {
            return Some("the header of the block names another slab");
        }
        #[cfg(not(feature = "debug-mode"))]
        if (*block).canary != block_free_stamp() {
            return Some("the block is not stamped free");
        }
        None
    }

    /// Why 'block' is not one of the blocks of this slab.
    pub unsafe fn ownership_problem(&self, block: *const FreeBlock) -> Option<&'static str> {
        if (*block).class_index != self.class_idx {
            return Some("the block is of another class than the slab");
        }
        let first = self as *const Slab as usize + self.first_block_offset;
        let at = block as usize;
        if at < first || at - first >= self.total_blocks * self.block_size {
            return Some("the block lies outside the block area of the slab");
        }
        if (at - first) % self.block_size != 0 {
            return Some("the block does not start at a block boundary of the slab");
        }
        None
    }

    /// Allocates an object from this slab. The head of the free list is
    /// checked before anything is read through it. Outside debug builds a
    /// head that fails is reported and the rest of the list is given up;
    /// those blocks stay unused for the life of the slab.
    pub unsafe fn allocate(&mut self) -> *mut FreeBlock {
        #[cfg(feature = "debug-mode")]
        {
            // Invariant check: verify free blocks available.
            if !(self.free_blocks > 0
                && (!self.free_list.is_null() || self.next_new < self.total_blocks))
            {
                Self::assert_fast(false, "Allocate from exhausted slab");
            }
        }
        if !self.free_list.is_null() {
            if let Some(problem) = self.free_list_head_problem(self.free_list.cast()) {
                #[cfg(feature = "debug-mode")]
                {
                    Self::assert_fast(false, problem);
                }
                #[cfg(not(feature = "debug-mode"))]
                {
                    self.give_up_free_list(problem);
                }
            }
        }
        if !self.free_list.is_null() {
            let block = self.free_list;
            self.free_list = (*block).next;
            self.free_blocks -= 1;
            return block;
        }
        if self.next_new < self.total_blocks {
            // Carve the next virgin block (release lazy wiring).
            let block = (self as *mut Slab as *mut u8)
                .add(self.first_block_offset + self.next_new * self.block_size)
                as *mut FreeBlock;
            (*block).slab = self as *mut Slab;
            (*block).class_index = self.class_idx;
            #[cfg(feature = "debug-mode")]
            {
                (*block).canary = 0;
            }
            #[cfg(not(feature = "debug-mode"))]
            {
                (*block).canary = block_free_stamp(); // enters free-container space
            }
            self.next_new += 1;
            self.free_blocks -= 1;
            return block;
        }
        core::ptr::null_mut()
    }

    /// Returns an object to this slab's free list.
    pub unsafe fn deallocate(&mut self, ptr: *mut c_void) {
        let block = ptr as *mut FreeBlock;
        #[cfg(feature = "debug-mode")]
        {
            Self::assert_fast(
                std::ptr::eq((*block).slab, self),
                "Block returned to wrong slab",
            );
            Self::assert_fast(
                self.free_blocks < self.total_blocks,
                "Double free / free_blocks overflow",
            );
            Self::assert_fast(
                self.free_list != block,
                "Double return of the free-list head",
            );
        }
        if self.free_list == block {
            // Guard against double return of current free list head.
            return;
        }
        (*block).next = self.free_list;
        self.free_list = block;
        self.free_blocks += 1;
    }

    #[inline]
    pub fn is_full(&self) -> bool {
        self.free_blocks == 0
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.free_blocks == self.total_blocks
    }

    /// Gives up what is left of the free list after its head failed the
    /// check in allocate(). Blocks not carved yet remain this slab's to hand
    /// out; the dropped ones are never handed out again.
    pub unsafe fn give_up_free_list(&mut self, reason: &str) {
        let node = self.free_list as *const c_void;
        let uncarved = self.total_blocks.saturating_sub(self.next_new);
        let dropped = self.free_blocks.saturating_sub(uncarved);
        self.free_list = core::ptr::null_mut();
        self.free_blocks = uncarved;
        report_corrupt_slab_free_list(self, node, reason, dropped);
    }

    #[cfg(feature = "debug-mode")]
    unsafe fn assert_fast(cond: bool, msg: &str) {
        if !cond {
            let mut info = ViolationInfo::new(Violation::InternalInvariant);
            info.where_ = String::from(msg);
            report_violation(info);
        }
    }
}

/// Why the header of 'block' does not describe a block of the slab it names.
/// FreeBlock::slab sits right before the user area and can be overwritten by
/// the program, so the slab it names is trusted only once its header says
/// that the block is one of its own. The slab header is read only after its
/// address passed the plausibility check. 'block' itself has to be readable.
pub unsafe fn block_slab_problem(
    block: *const FreeBlock,
    arena_count: u32,
) -> Option<&'static str> {
    let slab = (*block).slab;
    if !is_plausible_heap_ptr(slab.cast()) {
        return Some("the address is not a plausible heap address");
    }
    if (*slab).magic != debug_pat::SLAB_MAGIC {
        return Some("the address is not the header of a slab");
    }
    if (*slab).arena_index >= arena_count {
        return Some("the slab names an arena that does not exist");
    }
    (*slab).ownership_problem(block)
}

/// Whether a header that failed block_slab_problem() names an address that is
/// not the header of any slab, as opposed to a slab that does not own the
/// block. Debug builds report the two as different violations.
pub unsafe fn names_no_slab(block: *const FreeBlock) -> bool {
    let slab = (*block).slab;
    !is_plausible_heap_ptr(slab.cast()) || (*slab).magic != debug_pat::SLAB_MAGIC
}

// ---------------------------------------------------------------------------
// One-shot diagnostics (reported once per process)
// ---------------------------------------------------------------------------
fn report_once(flag: &core::sync::atomic::AtomicBool) -> bool {
    !flag.swap(true, Ordering::Relaxed)
}

/// Diagnostic for a slab whose free list could not be trusted at its head:
/// reported once per process.
pub fn report_corrupt_slab_free_list(
    slab: *const Slab,
    node: *const c_void,
    reason: &str,
    dropped: usize,
) {
    use std::io::Write;
    static REPORTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    if report_once(&REPORTED) {
        unsafe {
            let _ = writeln!(
                std::io::stderr(),
                "[fastalloc-invariant] slab {:p} (class={}, arena={}): the head of its free \
                 list, {:p}, is not a free block of the slab ({}). The rest of that list is \
                 dropped; its {} block(s) stay unused for the life of the slab, which keeps \
                 serving the blocks it still owns. Allocator state is protected.",
                slab,
                (*slab).class_idx,
                (*slab).arena_index,
                node,
                reason,
                dropped
            );
        }
    }
}

/// Diagnostic for a returned block whose header names a slab that does not
/// own it: reported once per process.
pub fn report_foreign_slab(where_: &str, block: *const c_void, slab: *const c_void, reason: &str) {
    use std::io::Write;
    static REPORTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    if report_once(&REPORTED) {
        let _ = writeln!(
            std::io::stderr(),
            "[fastalloc-invariant] {}: the header of block {:p} names {:p} as its slab, but \
             {}. The block is dropped and never handed out again. Allocator state is \
             protected.",
            where_,
            block,
            slab,
            reason
        );
    }
}
