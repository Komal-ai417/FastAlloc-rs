//! Port of `fuzz/fuzz_core.h` — the shared fuzz harness: a byte-stream-driven
//! operation interpreter over the full public API, with a pointer ledger and
//! tag verification. `run(data)` consumes `data` as the op stream; the
//! standalone driver (`src/bin/fuzz_standalone.rs`) feeds it random streams,
//! the cargo-fuzz target (`fuzz/fuzz_targets/fuzz_ops.rs`) feeds it the
//! fuzzer's streams.

#![allow(dead_code)]

use fastalloc::{
    fast_aligned_alloc, fast_calloc, fast_free, fast_free_sized, fast_malloc, fast_realloc,
};

/// Ledger slots: each op indexes one of these.
pub const SLOTS: usize = 64;

// Op encoding (2 bytes fixed + size byte where used):
//   byte0 % 8: 0 malloc, 1 free, 2 calloc, 3 realloc, 4 aligned_alloc,
//              5 free_sized, 6 double-free of a previously freed slot (the
//              allocator must drop it safely), 7 foreign free (dropped).
//   byte1: slot index (% SLOTS)
//   byte2 (where used): size / alignment selector

const SIZES: [usize; 10] = [1, 5, 16, 24, 48, 96, 512, 4096, 8176, 64 * 1024];
const ALIGNMENTS: [usize; 6] = [16, 32, 64, 256, 4096, 4096];

/// One ledger slot.
#[derive(Default, Clone, Copy)]
struct Slot {
    ptr: *mut core::ffi::c_void,
    size: usize,
    tag: u64,
    freed: bool,
}

fn tag_write(p: *mut core::ffi::c_void, size: usize, tag: u64) {
    if p.is_null() || size < 8 {
        return;
    }
    unsafe {
        core::ptr::copy_nonoverlapping(tag.to_le_bytes().as_ptr(), p.cast::<u8>(), 8);
    }
}
fn tag_ok(p: *mut core::ffi::c_void, size: usize, tag: u64) -> bool {
    if p.is_null() {
        return true;
    }
    if size < 8 {
        return true;
    }
    unsafe {
        let mut got = [0u8; 8];
        core::ptr::copy_nonoverlapping(p.cast::<u8>(), got.as_mut_ptr(), 8);
        u64::from_le_bytes(got) == tag
    }
}

/// Runs the op stream. Panics (fuzz failure) on any allocator-side
/// corruption; returns the number of ops executed.
pub fn run(data: &[u8]) -> usize {
    let mut slots: Vec<Slot> = vec![Slot::default(); SLOTS];
    let mut op_count = 0usize;
    let mut seq: u64 = 0;

    let mut i = 0usize;
    while i + 2 <= data.len() {
        let op = data[i] % 8;
        let slot = (data[i + 1] as usize) % SLOTS;
        let sel = data.get(i + 2).copied().unwrap_or(0);
        i += 3;
        op_count += 1;
        seq = seq.wrapping_add(0x9E3779B97F4A7C15);

        match op {
            0 => {
                // malloc
                if !slots[slot].ptr.is_null() && !slots[slot].freed {
                    // slot busy: free it first with a tag check
                    let s = &slots[slot];
                    assert!(
                        tag_ok(s.ptr, s.size, s.tag),
                        "tag corrupted before overwrite (slot {slot})"
                    );
                    unsafe { fast_free(s.ptr) };
                }
                let size = SIZES[(sel as usize) % SIZES.len()];
                let p = unsafe { fast_malloc(size) };
                assert!(!p.is_null(), "fast_malloc({size}) returned null");
                let tag = seq | 0xD00D_0000_0000_0000 | slot as u64;
                tag_write(p, size, tag);
                slots[slot] = Slot {
                    ptr: p,
                    size,
                    tag,
                    freed: false,
                };
            }
            1 => {
                // free (verify the tag first)
                let s = &slots[slot];
                if !s.ptr.is_null() && !s.freed {
                    assert!(
                        tag_ok(s.ptr, s.size, s.tag),
                        "tag corrupted at free (slot {slot})"
                    );
                    unsafe { fast_free(s.ptr) };
                    slots[slot].freed = true;
                }
            }
            2 => {
                // calloc
                let n = (sel as usize % 8) + 1;
                let p = unsafe { fast_calloc(n, 16) };
                assert!(!p.is_null(), "fast_calloc({n}, 16) returned null");
                let bytes = n * 16;
                unsafe {
                    for k in 0..bytes {
                        assert_eq!(*p.cast::<u8>().add(k), 0, "calloc not zeroed (slot {slot})");
                    }
                }
                let tag = seq | 0xD00D_0000_0000_0000 | slot as u64;
                tag_write(p, bytes, tag);
                if !slots[slot].ptr.is_null() && !slots[slot].freed {
                    unsafe { fast_free(slots[slot].ptr) };
                }
                slots[slot] = Slot {
                    ptr: p,
                    size: bytes,
                    tag,
                    freed: false,
                };
            }
            3 => {
                // realloc
                let s = &slots[slot];
                if !s.ptr.is_null() && !s.freed {
                    let nsize = SIZES[(sel as usize) % SIZES.len()];
                    let q = unsafe { fast_realloc(s.ptr, nsize) };
                    assert!(!q.is_null(), "fast_realloc returned null");
                    // realloc preserves exactly min(old_size, new_size)
                    // bytes (an over-aligned block's stash carries its
                    // logical size, so a block allocated smaller than 8
                    // keeps only that many bytes - documented behaviour).
                    if s.size >= 8 && nsize >= 8 {
                        assert!(
                            tag_ok(q, 8, s.tag),
                            "realloc lost the leading bytes (slot {slot})"
                        );
                    }
                    let tag = seq | 0xD00D_0000_0000_0000 | slot as u64;
                    tag_write(q, nsize, tag);
                    slots[slot] = Slot {
                        ptr: q,
                        size: nsize,
                        tag,
                        freed: false,
                    };
                } else {
                    // realloc(null, n) == malloc
                    let nsize = SIZES[(sel as usize) % SIZES.len()];
                    let q = unsafe { fast_realloc(core::ptr::null_mut(), nsize) };
                    assert!(!q.is_null());
                    let tag = seq | 0xD00D_0000_0000_0000 | slot as u64;
                    tag_write(q, nsize, tag);
                    slots[slot] = Slot {
                        ptr: q,
                        size: nsize,
                        tag,
                        freed: false,
                    };
                }
            }
            4 => {
                // aligned_alloc
                if !slots[slot].ptr.is_null() && !slots[slot].freed {
                    let s = &slots[slot];
                    assert!(tag_ok(s.ptr, s.size, s.tag), "tag corrupted (slot {slot})");
                    unsafe { fast_free(s.ptr) };
                }
                let align = ALIGNMENTS[(sel as usize) % ALIGNMENTS.len()];
                let size = SIZES[(sel as usize) % SIZES.len()].min(1024);
                let p = unsafe { fast_aligned_alloc(align, size) };
                assert!(
                    !p.is_null(),
                    "fast_aligned_alloc({align}, {size}) returned null"
                );
                assert_eq!((p as usize) % align, 0, "alignment not honored ({align})");
                let tag = seq | 0xD00D_0000_0000_0000 | slot as u64;
                tag_write(p, size, tag);
                slots[slot] = Slot {
                    ptr: p,
                    size,
                    tag,
                    freed: false,
                };
            }
            5 => {
                // free_sized (matching hint)
                let s = &slots[slot];
                if !s.ptr.is_null() && !s.freed && s.size <= 8176 {
                    assert!(tag_ok(s.ptr, s.size, s.tag), "tag corrupted (slot {slot})");
                    unsafe { fast_free_sized(s.ptr, s.size) };
                    slots[slot].freed = true;
                }
            }
            6 => {
                // double free. Release builds: free a live block and free
                // it AGAIN immediately (same thread: the block cannot have
                // been re-handed-out in between, so the second free must be
                // rejected by the live/free state stamp, never corrupting
                // the freelist). Debug builds abort on the second free BY
                // DESIGN (the registry's fatal contract, verified by the
                // test_debug_aids death tests), so the harness frees once
                // there. A stale-pointer free after a re-handout is a
                // program use-after-free the API documents it cannot and
                // does not prevent, so the harness never frees stale
                // pointers that old.
                let s = &slots[slot];
                if !s.ptr.is_null() && !s.freed {
                    let ptr = s.ptr;
                    assert!(tag_ok(ptr, s.size, s.tag), "tag corrupted (slot {slot})");
                    unsafe { fast_free(ptr) };
                    #[cfg(not(feature = "debug-mode"))]
                    unsafe {
                        fast_free(ptr); // second free: dropped safely
                    }
                    slots[slot].freed = true;
                }
            }
            _ => {
                // foreign free: never a FastAlloc block; must be dropped
                // safely in every build. The addresses stay outside the
                // program's own object range (below the lowest mapping, or
                // non-canonical, or misaligned): those are dropped in every
                // build, while an aligned address inside the user-object
                // range is a fatal violation under debug-mode (by design).
                let foreign: *mut core::ffi::c_void = match sel % 3 {
                    0 => 0x08u64 as *mut core::ffi::c_void, // misaligned, below 0x10000
                    1 => 0xd90b_6085_fe36_8400usize as *mut core::ffi::c_void, // non-canonical
                    _ => 0x18u64 as *mut core::ffi::c_void, // below the lowest mapping
                };
                unsafe { fast_free(foreign) };
            }
        }
    }

    // Final sweep: every live block's tag must still be intact, and every
    // block frees cleanly.
    for (i, s) in slots.iter().enumerate() {
        if !s.ptr.is_null() && !s.freed {
            assert!(
                tag_ok(s.ptr, s.size, s.tag),
                "final tag corrupted (slot {i})"
            );
            unsafe { fast_free(s.ptr) };
        }
    }
    op_count
}

/// Drain the caches after a run (keeps long fuzz sessions from growing).
pub fn reset_state() {
    fastalloc::fast_alloc_purge_thread_cache();
    fastalloc::fast_alloc_purge();
}
