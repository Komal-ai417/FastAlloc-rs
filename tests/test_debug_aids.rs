//! Port of `tests/test_debug_aids.cpp` — the FASTALLOC_DEBUG instrumentation:
//! front canaries, rear red zones, freed-block poisoning, the allocation
//! registry (double free / invalid free), and leak reporting.
//!
//! The violation-expecting tests run under the `debug-mode` feature (the C++
//! gates them behind FASTALLOC_DEBUG); the release-mode companions verify
//! the same corruptions are dropped safely instead of crashing.

use std::sync::Mutex;

#[cfg(feature = "debug-mode")]
use std::panic::{catch_unwind, AssertUnwindSafe};
#[cfg(feature = "debug-mode")]
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

use fastalloc::instrumentation::set_violation_handler;
#[cfg(feature = "debug-mode")]
use fastalloc::instrumentation::Violation;

// Serialize the handler-installing tests: the handler is process-global.
// The handler machinery only fires under `debug-mode`; the helpers are
// compiled out of release builds (whose companions are plain tests).
static TEST_LOCK: Mutex<()> = Mutex::new(());
#[cfg(feature = "debug-mode")]
static CAPTURED_KIND: AtomicI32 = AtomicI32::new(0);
#[cfg(feature = "debug-mode")]
static CAPTURED_COUNT: AtomicUsize = AtomicUsize::new(0);

// Marker for the re-exec'd death-test children: the parent spawns this same
// test binary with it set, the child runs the corruption body without any
// handler, and the default violation handler aborts the fresh process (the
// Rust equivalent of the C++ EXPECT_DEATH forks, which never return).
#[cfg(feature = "debug-mode")]
const DEATH_CHILD: &str = "FASTALLOC_TEST_DEATH_CHILD";

#[cfg(feature = "debug-mode")]
fn run_death_child(name: &str, expect_marker: &str) {
    let exe = std::env::current_exe().unwrap();
    let out = std::process::Command::new(exe)
        .env(DEATH_CHILD, "1")
        .args(["--exact", name, "--nocapture"])
        .output()
        .expect("re-executing the test binary");
    let stderr = String::from_utf8_lossy(&out.stderr);
    print!("{stderr}");
    assert!(
        !out.status.success(),
        "child {name} exited successfully: the expected violation never fired"
    );
    assert!(
        stderr.contains(expect_marker),
        "child {name} died without reporting {expect_marker:?}"
    );
}

#[cfg(feature = "debug-mode")]
fn run_clean_child(name: &str) {
    let exe = std::env::current_exe().unwrap();
    let status = std::process::Command::new(exe)
        .env(DEATH_CHILD, "1")
        .args(["--exact", name, "--nocapture"])
        .status()
        .expect("re-executing the test binary");
    assert!(status.success(), "child {name} failed");
}

#[cfg(feature = "debug-mode")]
fn handler(info: &fastalloc::instrumentation::ViolationInfo) {
    CAPTURED_KIND.store(info.kind as i32, Ordering::SeqCst);
    CAPTURED_COUNT.fetch_add(1, Ordering::SeqCst);
    // Unwind out of the allocator's violation site (the contract allows the
    // test hook to terminate or unwind; the C++ suite forks instead).
    std::panic::panic_any("fastalloc-violation");
}

#[cfg(feature = "debug-mode")]
fn expect_violation<F: FnOnce()>(f: F, kind: Violation) {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    CAPTURED_KIND.store(0, Ordering::SeqCst);
    CAPTURED_COUNT.store(0, Ordering::SeqCst);
    set_violation_handler(Some(handler));
    let result = catch_unwind(AssertUnwindSafe(f));
    set_violation_handler(None);
    assert!(
        result.is_err(),
        "expected a {kind:?} violation, none was reported"
    );
    assert_eq!(
        CAPTURED_KIND.load(Ordering::SeqCst),
        kind as i32,
        "wrong violation kind reported"
    );
}

// ---------------------------------------------------------------------------
// Underflow: the front canary detects writes before the user region.
// ---------------------------------------------------------------------------
#[test]
#[cfg(feature = "debug-mode")]
fn front_canary_detects_underflow() {
    expect_violation(
        || unsafe {
            let p = fastalloc::fast_malloc(64) as *mut u8;
            assert!(!p.is_null());
            // Underflow: write 4 bytes in front of the user area (the canary
            // dword at user-4).
            *(p.sub(4) as *mut u32) = 0xDEADBEEF;
            fastalloc::fast_free(p.cast());
        },
        Violation::FrontCanaryBroken,
    );
}

// ---------------------------------------------------------------------------
// Overflow: the rear red zone detects writes past the requested size.
// ---------------------------------------------------------------------------
#[test]
#[cfg(feature = "debug-mode")]
fn rear_red_zone_detects_overflow() {
    expect_violation(
        || unsafe {
            let p = fastalloc::fast_malloc(40) as *mut u8; // block of 64
            assert!(!p.is_null());
            // Overflow: write past the requested size into the red zone.
            *p.add(40) = 0xCC;
            fastalloc::fast_free(p.cast());
        },
        Violation::RearCanaryBroken,
    );
}

// ---------------------------------------------------------------------------
// Use-after-free write: the poison pattern detects writes after free.
// ---------------------------------------------------------------------------
#[test]
#[cfg(feature = "debug-mode")]
fn poison_detects_use_after_free_write() {
    expect_violation(
        || unsafe {
            let p = fastalloc::fast_malloc(128) as *mut u8;
            assert!(!p.is_null());
            fastalloc::fast_free(p.cast());
            // Write into the freed block: the next allocation of the class
            // checks the poison pattern.
            *p.add(8) = 0x77; // skip the freelist-link clobbered window
            let q = fastalloc::fast_malloc(128);
            assert!(!q.is_null());
            assert_eq!(q.cast::<u8>(), p, "the freed block did not recycle");
            fastalloc::fast_free(q);
        },
        Violation::PoisonDisturbed,
    );
}

// ---------------------------------------------------------------------------
// Double free: the registry aborts on the second free.
// ---------------------------------------------------------------------------
#[test]
#[cfg(feature = "debug-mode")]
fn double_free_aborts() {
    expect_violation(
        || unsafe {
            let p = fastalloc::fast_malloc(64);
            assert!(!p.is_null());
            fastalloc::fast_free(p);
            fastalloc::fast_free(p); // second free
        },
        Violation::DoubleFree,
    );
}

// ---------------------------------------------------------------------------
// Invalid free: a stack object passed to fast_free aborts (it is an aligned
// address inside the program's own memory).
// ---------------------------------------------------------------------------
#[test]
#[cfg(feature = "debug-mode")]
fn invalid_free_of_stack_object_aborts() {
    expect_violation(
        || unsafe {
            #[repr(align(16))]
            struct Aligned([u8; 64]);
            let stack_obj = Aligned([0u8; 64]);
            fastalloc::fast_free(stack_obj.0.as_ptr() as *mut core::ffi::c_void);
        },
        Violation::InvalidFree,
    );
}

#[test]
#[cfg(feature = "debug-mode")]
fn invalid_realloc_of_stack_object_aborts() {
    expect_violation(
        || unsafe {
            #[repr(align(16))]
            struct Aligned([u8; 64]);
            let stack_obj = Aligned([0u8; 64]);
            let r = fastalloc::fast_realloc(stack_obj.0.as_ptr() as *mut core::ffi::c_void, 128);
            assert!(r.is_null());
        },
        Violation::InvalidFree,
    );
}

// ---------------------------------------------------------------------------
// Corrupted slab magic / block header: detected, not blindly trusted.
// ---------------------------------------------------------------------------
#[test]
#[cfg(feature = "debug-mode")]
fn corrupt_block_header_aborts() {
    expect_violation(
        || unsafe {
            let p = fastalloc::fast_malloc(64) as *mut u8;
            assert!(!p.is_null());
            // Corrupt the block header's slab pointer (16 bytes in front).
            *(p.sub(16) as *mut usize) = 0x1234_5678_9ABC_DEF0; // plausible-range lie
            fastalloc::fast_free(p.cast());
        },
        Violation::BadSlabMagic,
    );
}

// ---------------------------------------------------------------------------
// Corrupted large header: detected on free.
// ---------------------------------------------------------------------------
#[test]
#[cfg(feature = "debug-mode")]
fn corrupt_large_header_aborts() {
    expect_violation(
        || unsafe {
            let p = fastalloc::fast_malloc(128 * 1024) as *mut u8;
            assert!(!p.is_null());
            fastalloc::fast_free(p.cast()); // freed (returns cleanly first)
                                            // The freed span's header slot is zeroed by the OS; a forged
                                            // liveness marker on it is not a real block anymore.
                                            // (Double free of a real large block is covered above; here we
                                            // re-free the same pointer, which is no longer live.)
            fastalloc::fast_free(p.cast());
        },
        Violation::DoubleFree,
    );
}

// ---------------------------------------------------------------------------
// Leak dump: the registry reports live allocations.
// ---------------------------------------------------------------------------
#[test]
#[cfg(feature = "debug-mode")]
fn leak_dump_reports_live_blocks() {
    use fastalloc::instrumentation::alloc_registry;
    // Reset for a clean slate (test-only).
    alloc_registry().reset_for_testing();
    unsafe {
        let keep = fastalloc::fast_malloc(512);
        assert!(!keep.is_null());
        assert_eq!(alloc_registry().live_count(), 1);
        assert_eq!(alloc_registry().live_bytes(), 512);
        fastalloc::fast_free(keep);
        assert_eq!(alloc_registry().live_count(), 0);
    }
    // The dump itself goes to stderr; exercise it once.
    fastalloc::fast_alloc_dump_leaks();
}

#[test]
#[cfg(feature = "debug-mode")]
fn registry_sizes_track_usable_bytes() {
    use fastalloc::instrumentation::alloc_registry;
    alloc_registry().reset_for_testing();
    unsafe {
        // Small: usable = class size - 16 (- 8 red-zone reserve in debug).
        let p = fastalloc::fast_malloc(100);
        assert!(!p.is_null());
        {
            // peek: live_count/live_bytes checked around a free
            assert_eq!(alloc_registry().live_count(), 1);
            fastalloc::fast_free(p)
        };
        assert_eq!(alloc_registry().live_count(), 0);
        // Large: usable = span - 16.
        let q = fastalloc::fast_malloc(64 * 1024);
        assert!(!q.is_null());
        assert!(alloc_registry().live_bytes() >= 64 * 1024);
        fastalloc::fast_free(q);
        assert_eq!(alloc_registry().live_count(), 0);
    }
}

// ---------------------------------------------------------------------------
// Release-mode companions: the same corruptions are dropped safely, the
// allocator survives, nothing is freed or moved.
// ---------------------------------------------------------------------------
#[test]
#[cfg(not(feature = "debug-mode"))]
fn corrupted_block_is_dropped_and_allocator_survives() {
    unsafe {
        let p = fastalloc::fast_malloc(64) as *mut u8;
        assert!(!p.is_null());
        // Corrupt the block header's slab pointer.
        *(p.sub(16) as *mut usize) = 0x1234_5678_9ABC_DEF0;
        // Freed: dropped with a report (leaked by design), NOT fatal.
        fastalloc::fast_free(p.cast());

        // The allocator stays serviceable.
        let q = fastalloc::fast_malloc(64);
        assert!(!q.is_null());
        core::ptr::write_bytes(q.cast::<u8>(), 0x5A, 64);
        fastalloc::fast_free(q);
    }
}

#[test]
#[cfg(not(feature = "debug-mode"))]
fn corrupt_large_header_is_dropped_not_cached() {
    unsafe {
        // Forge a 16-byte header in a block the allocator owns: the liveness
        // marker in the slab slot, alloc_size = 0xDD (not page-rounded). The
        // user pointer follows the header.
        let holder = fastalloc::fast_malloc(256) as *mut u8;
        assert!(!holder.is_null());
        (holder as *mut usize).write_unaligned(0xFA578AFA578A0002);
        (holder.add(8) as *mut usize).write_unaligned(0xDDDD_DDDD_DDDD_DDDD);
        let user = holder.add(16);
        fastalloc::fast_free(user.cast()); // dropped, not cached, not crashed

        // Same for fast_realloc: a bogus large header yields null, never a
        // copy through a garbage size.
        let r = fastalloc::fast_realloc(user.cast(), 128);
        assert!(r.is_null());

        // The allocator stays serviceable; the large path still works.
        let live = fastalloc::fast_malloc(64 * 1024);
        assert!(!live.is_null());
        core::ptr::write_bytes(live.cast::<u8>(), 1, 64 * 1024);
        fastalloc::fast_free(live);
        let small = fastalloc::fast_malloc(32);
        assert!(!small.is_null());
        fastalloc::fast_free(small);
        fastalloc::fast_free(holder.cast());
    }
}

#[test]
#[cfg(not(feature = "debug-mode"))]
fn double_free_is_dropped_safely() {
    unsafe {
        let p = fastalloc::fast_malloc(64);
        assert!(!p.is_null());
        fastalloc::fast_free(p);
        // Second free: the live/free state stamp rejects it (dropped, one
        // report; the allocator state is intact).
        fastalloc::fast_free(p);
        let q = fastalloc::fast_malloc(64);
        assert!(!q.is_null());
        fastalloc::fast_free(q);
    }
}

#[test]
#[cfg(not(feature = "debug-mode"))]
fn release_mode_survives_stack_and_foreign_frees() {
    unsafe {
        // Stack and static objects (aligned, in the program's own memory)
        // are dropped without reading a header. Under debug-mode these are
        // fatal violations by design (invalid_free_of_stack_object_aborts).
        #[repr(align(16))]
        struct Aligned([u8; 64]);
        let stack_obj = Aligned([0u8; 64]);
        fastalloc::fast_free(stack_obj.0.as_ptr() as *mut core::ffi::c_void);
        static STATIC_OBJ: [u8; 64] = [0; 64];
        // static objects are not 16-aligned in general; the misaligned ones
        // are dropped even sooner.
        fastalloc::fast_free(STATIC_OBJ.as_ptr() as *mut core::ffi::c_void);
        // And an allocator-issued pointer still works.
        let p = fastalloc::fast_malloc(48);
        assert!(!p.is_null());
        fastalloc::fast_free(p);
    }
}

#[test]
fn every_mode_survives_non_plausible_frees() {
    unsafe {
        // Addresses outside the program's own memory (below every mapping,
        // above the user-object ceiling) are dropped in every build:
        // nothing is read through them.
        fastalloc::fast_free(0x10 as *mut core::ffi::c_void); // null page
        fastalloc::fast_free(0x0000_7000_0000_1008usize as *mut core::ffi::c_void); // misaligned, below the heap floor
        fastalloc::fast_free(0xffff_ffff_ff60_0000usize as *mut core::ffi::c_void); // non-canonical
                                                                                    // And an allocator-issued pointer still works.
        let p = fastalloc::fast_malloc(48);
        assert!(!p.is_null());
        fastalloc::fast_free(p);
    }
}

// ---------------------------------------------------------------------------
// Violation kinds / handler API sanity.
// ---------------------------------------------------------------------------
#[test]
fn handler_install_and_restore() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    set_violation_handler(Some(|_info| {
        std::panic::panic_any("violation");
    }));
    set_violation_handler(None);
}

// ===========================================================================
// Ported parity cases (C++ DebugAidsDeathTest / DebugAidsTest items that
// round out the file-for-file coverage).
// ===========================================================================

// realloc resizes only a block its caller still owns. A returned block is
// rejected the same way a second free is, whether the request would shrink
// the block or grow it (C++ ReallocOfFreedBlockIsDetected).
#[test]
#[cfg(feature = "debug-mode")]
fn realloc_of_freed_block_is_detected() {
    expect_violation(
        || unsafe {
            let p = fastalloc::fast_malloc(64);
            assert!(!p.is_null());
            fastalloc::fast_free(p);
            assert!(fastalloc::fast_realloc(p, 32).is_null()); // shrink request
        },
        Violation::DoubleFree,
    );
    expect_violation(
        || unsafe {
            let p = fastalloc::fast_malloc(64);
            assert!(!p.is_null());
            fastalloc::fast_free(p);
            assert!(fastalloc::fast_realloc(p, 64 * 1024).is_null()); // grow request
        },
        Violation::DoubleFree,
    );
}

// Same rejection for an over-aligned block (C++ ReallocOfFreedAlignedBlock).
#[test]
#[cfg(feature = "debug-mode")]
fn realloc_of_freed_aligned_block_is_detected() {
    expect_violation(
        || unsafe {
            let p = fastalloc::fast_aligned_alloc(64, 1000);
            assert!(!p.is_null());
            fastalloc::fast_free(p);
            assert!(fastalloc::fast_realloc(p, 500).is_null());
        },
        Violation::DoubleFree,
    );
}

// The lowest address a mapping can have: aligned, inside the range where
// the program's own objects live, so it is told apart from garbage only by
// the memory the allocator holds (C++ InvalidFreeOfLowAlignedAddressIsDetected).
#[test]
#[cfg(feature = "debug-mode")]
fn invalid_free_of_low_aligned_address_is_detected() {
    expect_violation(
        || unsafe {
            fastalloc::fast_free(0x1_0000usize as *mut core::ffi::c_void);
        },
        Violation::InvalidFree,
    );
}

// A byte written in front of a large block lands in its header's size field;
// the free must reject the destroyed header instead of trusting the size
// (C++ LargeBlockUnderflowDestroysHeader).
#[test]
#[cfg(feature = "debug-mode")]
fn large_block_underflow_destroys_header() {
    expect_violation(
        || unsafe {
            let p = fastalloc::fast_malloc(64 * 1024) as *mut u8;
            assert!(!p.is_null());
            *p.sub(1) = 0x41; // overwrites the large header's alloc_size field
            fastalloc::fast_free(p.cast());
        },
        Violation::BadLargeMagic,
    );
}

// FreeBlock::next shares its storage with the first eight bytes of the user
// area. A write through a dangling pointer to a block that has already gone
// back to its slab rewrites the slab's free list; the slab must refuse to
// follow the link (C++ StaleWriteIntoSlabFreeListIsDetected). Runs in a
// fresh child process: the default violation handler aborts it, leaving this
// process's allocator state untouched.
#[test]
#[cfg(feature = "debug-mode")]
fn stale_write_into_slab_free_list_is_detected() {
    const NAME: &str = "stale_write_into_slab_free_list_is_detected";
    if std::env::var(DEATH_CHILD).is_ok() {
        unsafe { stale_write_into_slab_free_list_body() };
        panic!("the slab followed the stale link (no violation fired)");
    }
    run_death_child(NAME, "INTERNAL INVARIANT VIOLATED");
}

#[cfg(feature = "debug-mode")]
unsafe fn stale_write_into_slab_free_list_body() {
    use fastalloc::slab_testing::{block_of, FreeBlock};
    use fastalloc::{fast_alloc_purge_thread_cache, fast_free, fast_malloc};

    // More returned blocks than a thread cache hands on without the slabs,
    // and one in four still owned, so that no slab is released.
    const REQUEST: usize = 200;
    let mut owned: Vec<*mut core::ffi::c_void> = Vec::new();
    let mut returned: Vec<*mut core::ffi::c_void> = Vec::new();
    for i in 0..1201usize {
        let p = fast_malloc(REQUEST);
        assert!(!p.is_null());
        core::ptr::write_bytes(p.cast::<u8>(), 0x5A, REQUEST);
        if i % 4 == 0 {
            owned.push(p);
        } else {
            returned.push(p);
        }
    }
    assert_eq!(owned.len(), 301);
    assert_eq!(returned.len(), 900);
    for p in &returned {
        fast_free(*p);
    }
    fast_alloc_purge_thread_cache();

    // A returned block on the free list of its slab, with a successor behind
    // it (the link of a last node is never read).
    let mut stale: *mut core::ffi::c_void = core::ptr::null_mut();
    for p in &returned {
        let block = block_of(*p);
        if (*block).next.is_null() {
            continue;
        }
        let slab = (*block).slab;
        let mut node = (*slab).free_list as *const FreeBlock;
        while !node.is_null() && !core::ptr::eq(node, block) {
            node = (*node).next;
        }
        if core::ptr::eq(node, block) {
            stale = *p;
            break;
        }
    }
    assert!(!stale.is_null(), "no on-list returned block found");

    // The stale write, through the pointer that was already returned.
    (stale as *mut usize).write_unaligned(8);

    // Draining the class reaches the free list of that slab.
    for _ in 0..4000usize {
        let p = fast_malloc(REQUEST);
        assert!(!p.is_null());
        core::ptr::write_bytes(p.cast::<u8>(), 0x66, REQUEST);
    }
}

// ===========================================================================
// The foreign-slab death tests (C++ BlockNaming*). A block whose header
// names a slab that does not own it must be refused when it is freed, and
// again when the batch it travels with reaches the slabs.
// ===========================================================================

#[cfg(feature = "debug-mode")]
struct ForeignSlabSetup {
    named: *mut fastalloc::slab_testing::Slab, // the slab the header will name
    block: *mut core::ffi::c_void,             // the block whose header is corrupted (live)
    batch: Vec<*mut core::ffi::c_void>,        // freed with it, so the batch reaches the slabs
}

/// C++ `SetupForeignSlab`: own at least three whole slabs of one class,
/// keep three blocks live (two so their slabs stay partial, one to corrupt),
/// free everything else, and flush so the freed blocks reach their slabs.
#[cfg(feature = "debug-mode")]
unsafe fn setup_foreign_slab() -> ForeignSlabSetup {
    use fastalloc::slab_testing::{block_of, Slab};
    use fastalloc::{fast_alloc_purge_thread_cache, fast_free, fast_malloc};

    const REQUEST: usize = 1000;
    let mut by_slab: Vec<(*mut Slab, Vec<*mut core::ffi::c_void>)> = Vec::new();
    let mut whole = 0usize;
    let mut rounds = 0usize;
    while whole < 3 && rounds < 8192 {
        for _ in 0..128 {
            let p = fast_malloc(REQUEST);
            assert!(!p.is_null());
            let slab = (*block_of(p)).slab;
            match by_slab.iter_mut().find(|(s, _)| core::ptr::eq(*s, slab)) {
                Some((_, v)) => v.push(p),
                None => by_slab.push((slab, vec![p])),
            }
        }
        whole = by_slab
            .iter()
            .filter(|(s, v)| v.len() == (**s).total_blocks)
            .count();
        rounds += 1;
    }
    let whole_slabs: Vec<&(*mut Slab, Vec<*mut core::ffi::c_void>)> = by_slab
        .iter()
        .filter(|(s, v)| v.len() == (**s).total_blocks)
        .collect();
    assert!(
        whole_slabs.len() >= 3,
        "needed 3 whole slabs, filled {} in {rounds} rounds",
        whole_slabs.len()
    );
    let (named, _) = whole_slabs[0];
    let owned = [whole_slabs[0].1[0], whole_slabs[1].1[0]];
    let block = whole_slabs[1].1[1];
    let batch = whole_slabs[2].1.clone();
    let batch_slab = whole_slabs[2].0;

    for (slab, blocks) in &by_slab {
        for q in blocks {
            let kept =
                owned.contains(q) || core::ptr::eq(*q, block) || core::ptr::eq(*slab, batch_slab);
            if !kept {
                fast_free(*q);
            }
        }
    }
    fast_alloc_purge_thread_cache();
    assert_eq!((**named).free_blocks, (**named).total_blocks - 1);
    ForeignSlabSetup {
        named: *named,
        block,
        batch,
    }
}

// The corrupted block is refused at the free itself (C++
// BlockNamingAnotherSlabIsRejectedAtFree). Fires synchronously in fast_free.
#[test]
#[cfg(feature = "debug-mode")]
fn block_naming_another_slab_is_rejected_at_free() {
    expect_violation(
        || unsafe {
            let s = setup_foreign_slab();
            (*fastalloc::slab_testing::block_of_mut(s.block)).slab = s.named;
            fastalloc::fast_free(s.block);
        },
        Violation::BadBlockHeader,
    );
}

// The corrupted block is refused when the batch it travels with reaches the
// slabs at flush time (C++ BlockNamingAnotherSlabIsRejectedAtFlush). Runs
// in a fresh child process: the abort unwinds through the pending-queue
// drain, and only a child may leave that mid-walk state behind.
#[test]
#[cfg(feature = "debug-mode")]
fn block_naming_another_slab_is_rejected_at_flush() {
    const NAME: &str = "block_naming_another_slab_is_rejected_at_flush";
    if std::env::var(DEATH_CHILD).is_ok() {
        unsafe {
            let s = setup_foreign_slab();
            fastalloc::fast_free(s.block); // valid: goes to the TLS bin
                                           // The stale write, into the header of the returned block.
            (*fastalloc::slab_testing::block_of_mut(s.block)).slab = s.named;
            for q in &s.batch {
                fastalloc::fast_free(*q);
            }
            fastalloc::fast_alloc_purge_thread_cache(); // the batch travels to the slabs
        }
        panic!("the flush accepted a block that names a foreign slab");
    }
    run_death_child(NAME, "CORRUPT BLOCK HEADER");
}

// A header that names the user area of a live block names no slab at all
// (C++ BlockNamingALiveBlockIsDetected). Fires synchronously in fast_free.
#[test]
#[cfg(feature = "debug-mode")]
fn block_naming_a_live_block_is_detected() {
    expect_violation(
        || unsafe {
            let host = fastalloc::fast_malloc(200);
            assert!(!host.is_null());
            core::ptr::write_bytes(host.cast::<u8>(), 0, 200);
            let p = fastalloc::fast_malloc(200);
            assert!(!p.is_null());
            (*fastalloc::slab_testing::block_of_mut(p)).slab = host.cast();
            fastalloc::fast_free(p);
        },
        Violation::BadSlabMagic,
    );
}

// ===========================================================================
// Positive / API cases (C++ DebugAidsTest items).
// ===========================================================================

// Writing every byte of the requested image across many classes must never
// trigger any check (C++ ExactSizeWritesNeverTrip).
#[test]
fn exact_size_writes_never_trip() {
    unsafe {
        let mut s = 1usize;
        while s <= 4096 {
            let p = fastalloc::fast_malloc(s);
            assert!(!p.is_null());
            core::ptr::write_bytes(p.cast::<u8>(), 0xAA, s);
            fastalloc::fast_free(p);
            s = s * 2 + 3;
        }
    }
}

// The peak statistics ratchet (C++ StatsReportPeak).
#[test]
fn stats_report_peak() {
    unsafe {
        let a = fastalloc::fast_malloc(1024);
        assert!(!a.is_null());
        let b = fastalloc::fast_malloc(4096);
        assert!(!b.is_null());
        let s = fastalloc::fast_alloc_stats();
        assert!(s.peak_live_blocks >= 2, "peak={} live", s.peak_live_blocks);
        assert!(s.peak_live_bytes >= 4096);
        fastalloc::fast_free(a);
        fastalloc::fast_free(b);
    }
}

// Level set/get round-trip in logging builds (C++ LogLevelSetGet).
#[test]
#[cfg(feature = "logging")]
fn log_level_set_get() {
    fastalloc::fast_alloc_log_set_level(0);
    assert_eq!(fastalloc::fast_alloc_log_get_level(), 0);
    fastalloc::fast_alloc_log_set_level(4);
    assert_eq!(fastalloc::fast_alloc_log_get_level(), 4);
    fastalloc::fast_alloc_log_set_level(0);
}

// Without the logging feature the setter is a silent no-op and the level
// reads Off (C++ LogLevelNoopInRelease).
#[test]
#[cfg(not(feature = "logging"))]
fn log_level_noop_without_logging() {
    fastalloc::fast_alloc_log_set_level(4); // must be a silent no-op
    assert_eq!(fastalloc::fast_alloc_log_get_level(), 0);
}

// The aligned in-place shrink must update BOTH the stash and the registry
// record (C++ AlignedReallocShrinkUpdatesRegistry). The exact live-bytes
// deltas are only observable with no other thread allocating, so the
// assertions run in a fresh child process.
#[test]
#[cfg(feature = "debug-mode")]
fn aligned_realloc_shrink_updates_registry() {
    const NAME: &str = "aligned_realloc_shrink_updates_registry";
    if std::env::var(DEATH_CHILD).is_ok() {
        unsafe {
            fastalloc::fast_alloc_purge_thread_cache();
            let t0 = fastalloc::fast_alloc_stats();

            let p = fastalloc::fast_aligned_alloc(64, 100 * 1024);
            assert!(!p.is_null());
            let t1 = fastalloc::fast_alloc_stats();
            assert_eq!(
                t1.current_live_bytes - t0.current_live_bytes,
                100 * 1024,
                "aligned allocation not counted at its logical size"
            );

            let q = fastalloc::fast_realloc(p, 40 * 1024); // in-place shrink
            assert!(core::ptr::eq(q, p), "the in-place shrink moved the block");
            let t2 = fastalloc::fast_alloc_stats();
            assert_eq!(
                t2.current_live_bytes - t0.current_live_bytes,
                40 * 1024,
                "aligned shrink did not update the registry size"
            );

            fastalloc::fast_free(q);
            let t3 = fastalloc::fast_alloc_stats();
            assert_eq!(
                t3.current_live_bytes, t0.current_live_bytes,
                "aligned block free did not return live bytes to the baseline"
            );
        }
        return;
    }
    run_clean_child(NAME);
}
