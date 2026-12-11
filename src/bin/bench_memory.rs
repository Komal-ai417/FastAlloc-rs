//! Port of `benchmarks/bench_memory.cpp` — the side-by-side memory stress
//! benchmark: allocation storms with time + peak RSS measurement.
//!
//! USAGE:
//!   bench_memory [--threads N] [--allocs N] [--size N] [--cycles N]
//!                [--alloc fast|std] [--label NAME]
//!
//! Phases per cycle: allocate `allocs` blocks of `size` per thread (tagged),
//! verify every tag, free everything, then report time and RSS. The final
//! cycle reports retention after the allocator's best-effort purge.

use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

#[derive(Clone, Copy)]
struct Api {
    malloc: unsafe fn(usize) -> *mut core::ffi::c_void,
    free: unsafe fn(*mut core::ffi::c_void),
}
unsafe fn sys_malloc(size: usize) -> *mut core::ffi::c_void {
    libc::malloc(size)
}
unsafe fn sys_free(ptr: *mut core::ffi::c_void) {
    libc::free(ptr)
}
unsafe fn fast_malloc_shim(size: usize) -> *mut core::ffi::c_void {
    fastalloc::fast_malloc(size)
}
unsafe fn fast_free_shim(ptr: *mut core::ffi::c_void) {
    fastalloc::fast_free(ptr)
}

fn rss_now() -> usize {
    if let Ok(s) = std::fs::read_to_string("/proc/self/statm") {
        let mut it = s.split_whitespace();
        let _ = it.next();
        if let Some(rss) = it.next() {
            if let Ok(pages) = rss.parse::<usize>() {
                return pages * 4096;
            }
        }
    }
    0
}
fn rss_peak() -> usize {
    #[cfg(unix)]
    {
        unsafe {
            let mut usage: libc::rusage = core::mem::zeroed();
            libc::getrusage(libc::RUSAGE_SELF, &mut usage);
            (usage.ru_maxrss as usize) * 1024
        }
    }
    #[cfg(windows)]
    {
        // ru_maxrss analog: the process working-set peak, the same quantity
        // the C++ benchmark reports on Windows.
        #[repr(C)]
        struct ProcessMemoryCounters {
            cb: u32,
            page_fault_count: u32,
            peak_working_set_size: usize,
            working_set_size: usize,
            quota_peak_paged_pool_usage: usize,
            quota_paged_pool_usage: usize,
            quota_peak_non_paged_pool_usage: usize,
            quota_non_paged_pool_usage: usize,
            pagefile_usage: usize,
            peak_pagefile_usage: usize,
        }
        extern "system" {
            fn GetCurrentProcess() -> *mut core::ffi::c_void;
            // The kernel32 export of the PSAPI function since Windows 7
            // (what the SDK's own headers call it with PSAPI_VERSION=2);
            // the plain GetProcessMemoryInfo symbol lives in psapi.lib,
            // which is not in rustc's default link set.
            fn K32GetProcessMemoryInfo(
                process: *mut core::ffi::c_void,
                ppsmem_counters: *mut ProcessMemoryCounters,
                cb: u32,
            ) -> i32;
        }
        unsafe {
            let mut pmc: ProcessMemoryCounters = core::mem::zeroed();
            pmc.cb = core::mem::size_of::<ProcessMemoryCounters>() as u32;
            if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) != 0 {
                pmc.peak_working_set_size
            } else {
                0
            }
        }
    }
}
fn mb(b: usize) -> f64 {
    b as f64 / (1024.0 * 1024.0)
}
fn now_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

struct Params {
    threads: usize,
    allocs: usize,
    size: usize,
    cycles: usize,
    fast: bool,
}
impl Default for Params {
    fn default() -> Self {
        Params {
            threads: 4,
            allocs: 20_000,
            size: 4096,
            cycles: 3,
            fast: true,
        }
    }
}

#[derive(Clone, Copy)]
struct SendPtr(*mut core::ffi::c_void);
unsafe impl Send for SendPtr {}
unsafe impl Sync for SendPtr {}

fn main() {
    let mut p = Params::default();
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        let a = args[i].as_str();
        let mut next = || -> Option<String> {
            i += 1;
            args.get(i).cloned()
        };
        match a {
            "--threads" => {
                if let Some(v) = next() {
                    p.threads = v.parse().unwrap_or(4);
                }
            }
            "--allocs" => {
                if let Some(v) = next() {
                    p.allocs = v.parse().unwrap_or(20_000);
                }
            }
            "--size" => {
                if let Some(v) = next() {
                    p.size = v.parse().unwrap_or(4096);
                }
            }
            "--cycles" => {
                if let Some(v) = next() {
                    p.cycles = v.parse().unwrap_or(3);
                }
            }
            "--alloc" => {
                if let Some(v) = next() {
                    p.fast = v == "fast";
                }
            }
            "-h" | "--help" => {
                println!("usage: bench_memory [--threads N] [--allocs N] [--size N] [--cycles N] [--alloc fast|std]");
                return;
            }
            _ => {}
        }
        i += 1;
    }
    let api = if p.fast {
        Api {
            malloc: fast_malloc_shim,
            free: fast_free_shim,
        }
    } else {
        Api {
            malloc: sys_malloc,
            free: sys_free,
        }
    };
    let label = if p.fast { "FastAlloc" } else { "std-malloc" };

    println!(
        "=== bench_memory | {} | threads={} allocs={} size={} cycles={} ===",
        label, p.threads, p.allocs, p.size, p.cycles
    );
    let _ = std::io::stdout().flush();

    let bad_tags = Arc::new(AtomicU64::new(0));
    for cycle in 0..p.cycles {
        let rss0 = rss_now();
        let bad = Arc::clone(&bad_tags);

        // ---- alloc phase: every block tagged ----
        let t0 = now_ns();
        let all: Vec<Vec<SendPtr>> = std::thread::scope(|s| {
            let mut handles = Vec::new();
            for t in 0..p.threads {
                let bad = Arc::clone(&bad);
                handles.push(s.spawn(move || {
                    let _rng_seed = 0x9E3779B97F4A7C15 ^ (t as u64 + 1);
                    let mut v: Vec<SendPtr> = Vec::with_capacity(p.allocs);
                    for i in 0..p.allocs {
                        let sz = p.size;
                        let ptr = unsafe { (api.malloc)(sz) };
                        if ptr.is_null() {
                            eprintln!("OOM at thread {} block {}", t, i);
                            break;
                        }
                        let tag = ((t as u64) << 48) | (i as u64);
                        unsafe {
                            let b = tag.to_le_bytes();
                            core::ptr::copy_nonoverlapping(b.as_ptr(), ptr.cast::<u8>(), 8);
                        }
                        v.push(SendPtr(ptr));
                    }
                    // verify every tag before handing the batch back
                    let mut local_bad = 0u64;
                    for (i, sp) in v.iter().enumerate() {
                        let mut got = [0u8; 8];
                        unsafe {
                            core::ptr::copy_nonoverlapping(sp.0.cast::<u8>(), got.as_mut_ptr(), 8);
                        }
                        let want = ((t as u64) << 48) | (i as u64);
                        if u64::from_le_bytes(got) != want {
                            local_bad += 1;
                        }
                    }
                    if local_bad > 0 {
                        bad.fetch_add(local_bad, Ordering::Relaxed);
                    }
                    v
                }));
            }
            let mut all = Vec::new();
            for h in handles {
                all.push(h.join().unwrap());
            }
            all
        });
        let t1 = now_ns();

        // ---- free phase: everything goes back ----
        let t2 = now_ns();
        std::thread::scope(|s| {
            for per_thread in &all {
                s.spawn(move || {
                    for sp in per_thread {
                        unsafe { (api.free)(sp.0) };
                    }
                });
            }
        });
        let t3 = now_ns();

        let rss1 = rss_now();
        let peak = rss_peak();
        println!(
            "  cycle {}: alloc {:.1} ms ({:.0} ns/blk), free {:.1} ms ({:.0} ns/blk), rss {:.1}->{:.1}MB, peak {:.1}MB",
            cycle,
            (t1 - t0) as f64 / 1e6,
            (t1 - t0) as f64 / (p.threads * p.allocs) as f64,
            (t3 - t2) as f64 / 1e6,
            (t3 - t2) as f64 / (p.threads * p.allocs) as f64,
            mb(rss0),
            mb(rss1),
            mb(peak),
        );
        let _ = std::io::stdout().flush();
    }

    // best-effort return-to-OS
    if p.fast {
        fastalloc::fast_alloc_purge_thread_cache();
        fastalloc::fast_alloc_purge();
    } else {
        // glibc-only: give the libc arenas back to the OS (no equivalent in
        // other libcs or on Windows).
        #[cfg(all(unix, target_env = "gnu"))]
        unsafe {
            libc::malloc_trim(0);
        }
        #[cfg(not(all(unix, target_env = "gnu")))]
        let _ = ();
    }
    println!(
        "--- {} | retained after purge: {:.1}MB, peak: {:.1}MB, bad tags: {} ---",
        label,
        mb(rss_now()),
        mb(rss_peak()),
        bad_tags.load(Ordering::Relaxed)
    );
}
