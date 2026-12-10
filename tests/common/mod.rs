//! Shared helpers of the audit test files (the Rust analog of the shared
//! helpers of the C++ `tests/audit/` suite: the deterministic PRNG, the byte
//! pattern, and errno access).
//!
//! The C++ tests drive the allocator with `std::mt19937` streams; mt19937 is
//! ported here bit-for-bit so the audit files exercise the exact same
//! operation sequences as their C++ originals.

#![allow(dead_code)] // each audit binary uses a subset

use core::ffi::c_void;

// ---------------------------------------------------------------------------
// mt19937 (reference implementation; identical output to std::mt19937 for
// `rng()` calls after `Mt19937::new(seed)`).
// ---------------------------------------------------------------------------
pub struct Mt19937 {
    state: [u32; 624],
    index: usize,
}

impl Mt19937 {
    pub fn new(seed: u32) -> Self {
        let mut state = [0u32; 624];
        state[0] = seed;
        for i in 1..624usize {
            // mt[i] = 1812433253 * (mt[i-1] ^ (mt[i-1] >> 30)) + i
            state[i] = (state[i - 1] ^ (state[i - 1] >> 30))
                .wrapping_mul(1812433253)
                .wrapping_add(i as u32);
        }
        Mt19937 { state, index: 624 }
    }

    pub fn next(&mut self) -> u32 {
        if self.index >= 624 {
            self.generate();
        }
        let mut y = self.state[self.index];
        y ^= y >> 11;
        y ^= (y << 7) & 0x9D2C5680;
        y ^= (y << 15) & 0xEFC60000;
        y ^= y >> 18;
        self.index += 1;
        y
    }

    fn generate(&mut self) {
        for i in 0..624usize {
            let y = (self.state[i] & 0x8000_0000) | (self.state[(i + 1) % 624] & 0x7FFF_FFFF);
            let mut next = y >> 1;
            if y & 1 != 0 {
                next ^= 0x9908_B0DF;
            }
            self.state[i] = self.state[(i + 397) % 624] ^ next;
        }
        self.index = 0;
    }
}

// ---------------------------------------------------------------------------
// The byte pattern: PB(seed, i) = (seed * 2654435761 + i * 40503) >> 8.
// ---------------------------------------------------------------------------
pub fn pb(seed: usize, i: usize) -> u8 {
    ((seed
        .wrapping_mul(2654435761usize)
        .wrapping_add(i.wrapping_mul(40503usize)))
        >> 8) as u8
}

pub unsafe fn fill(p: *mut c_void, n: usize, seed: usize) {
    let c = p as *mut u8;
    for i in 0..n {
        *c.add(i) = pb(seed, i);
    }
}

pub unsafe fn verify(p: *const c_void, n: usize, seed: usize) -> bool {
    let c = p as *const u8;
    for i in 0..n {
        if *c.add(i) != pb(seed, i) {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// errno, read the way the platform keeps it (the library sets it via the
// same location: __errno_location on POSIX, the CRT's _errno slot on
// Windows, which _set_errno writes too).
// ---------------------------------------------------------------------------
#[cfg(unix)]
pub fn errno() -> i32 {
    unsafe { *libc::__errno_location() }
}

#[cfg(windows)]
pub fn errno() -> i32 {
    extern "system" {
        fn _errno() -> *mut core::ffi::c_int;
    }
    unsafe { *_errno() }
}

/// Set errno the way the platform keeps it (hygiene before a probe whose
/// result is asserted through it).
#[cfg(unix)]
pub fn set_errno(v: i32) {
    unsafe { *libc::__errno_location() = v }
}

#[cfg(windows)]
pub fn set_errno(v: i32) {
    extern "system" {
        fn _set_errno(value: i32);
    }
    unsafe { _set_errno(v) }
}

/// A per-binary lock that serializes the audit tests inside one test
/// executable: the C++ audit suite is one gtest process running its cases
/// sequentially, and several cases take exact before/after snapshots of
/// global counters. The Rust harness runs `#[test]`s on parallel worker
/// threads; holding this lock across each test restores the sequential
/// order the assertions are written for.
pub struct AuditLock(core::sync::atomic::AtomicBool);

impl AuditLock {
    pub const fn new() -> Self {
        AuditLock(core::sync::atomic::AtomicBool::new(false))
    }

    /// Returns a guard; the lock is held until the guard is dropped.
    pub fn lock(&'static self) -> AuditGuard {
        while self
            .0
            .compare_exchange_weak(
                false,
                true,
                core::sync::atomic::Ordering::Acquire,
                core::sync::atomic::Ordering::Relaxed,
            )
            .is_err()
        {
            std::thread::yield_now();
        }
        // The C++ audit suite runs every case sequentially on the main
        // gtest thread, so each case's exact before/after snapshots start
        // from a fully flushed counter accumulator. The Rust harness runs
        // #[test]s on different worker threads: the previous test on THIS
        // worker may have left unflushed batched counters behind, which
        // would land inside the next test's measured window the moment its
        // own traffic crosses the batch window. Flushing here (stats()
        // flushes the calling thread's counters) restores the sequential
        // semantics the assertions are written for.
        let _ = fastalloc::fast_alloc_stats();
        AuditGuard(&self.0)
    }
}

pub struct AuditGuard(&'static core::sync::atomic::AtomicBool);

impl Drop for AuditGuard {
    fn drop(&mut self) {
        // Flush this thread's batched counters BEFORE the next test can
        // start: the harness runs each test on its own thread, and when
        // that thread is retired its TLS destructor would flush the residue
        // into the global counters at an arbitrary later moment — inside
        // another test's measured window, breaking its exact accounting.
        // (The C++ suite never faces this: gtest runs every case on one
        // thread, and each case's own stats() calls keep it flushed.)
        let _ = fastalloc::fast_alloc_stats();
        self.0.store(false, core::sync::atomic::Ordering::Release);
    }
}
