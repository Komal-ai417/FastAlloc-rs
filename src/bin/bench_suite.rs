//! Port of `benchmarks/benchsuite/bench_suite.cpp` — the rigorous,
//! cross-allocator benchmark suite.
//!
//! METHODOLOGY (identical to the C++ original):
//!   * mimalloc-bench / Larsson & Lindgren workload shapes
//!   * BEM-style fixed-operation-count timing (deterministic, comparable)
//!   * one allocator per process (RSS is never cross-contaminated)
//!   * one untimed warm-up repetition before the measured ones; N reps;
//!     the analyzer takes medians
//!   * latency percentiles via batch-of-64 timing
//!   * every block is tagged on alloc and verified on free: results double as
//!     a correctness smoke test and prevent dead-code elimination
//!   * allocator-native statistics reported where available (FastAlloc
//!     stats) alongside OS-level RSS
//!
//! WORKLOADS (identical sequence for every allocator; RNG seeding is
//! allocator-independent):
//!   tiny            1 alloc + 1 free, sizes 1..32B           (op = pair)
//!   small-mixed     alloc/free pair, realistic size mixture  (op = pair)
//!   random-1-4096   alloc/free pair, uniform 1..4096B        (op = pair)
//!   ramp            live set ramps 0->W->0 repeatedly        (op = pair)
//!   churn           constant live set, random replacement     (op = pair)
//!   cache-thrash    churn with 512..1024B blocks, ~64MB set  (op = pair)
//!   cross-thread    MPSC: producers alloc, consumer frees    (op = pair)
//!   thread-churn    threads spawn/exit doing alloc bursts    (op = pair)
//!   large           64KB..512KB alloc + touch + free         (op = pair)
//!   realloc-grow    string-like geometric growth + verify    (op = realloc)
//!   overhead        memory accounting: live set, RSS, retention (op = object)
//!
//! USAGE (identical):
//!   bench_suite --alloc std|fast --label NAME --workload NAME [--threads N]
//!               [--ops N] [--reps R] [--warmup N] [--seed S] [--json FILE]
//!
//! Cross-allocator comparison: launch this SAME binary:
//!   glibc     : --alloc std                      (no preload)
//!   jemalloc  : --alloc std  + LD_PRELOAD=libjemalloc.so.2
//!   mimalloc  : --alloc std  + LD_PRELOAD=libmimalloc.so
//!   FastAlloc : --alloc fast

// Port-fidelity allows (see src/lib.rs for the rationale).
#![allow(
    clippy::needless_range_loop,
    clippy::field_reassign_with_default,
    clippy::redundant_clone,
    clippy::let_and_return
)]

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use fastalloc::{
    fast_alloc_purge, fast_alloc_purge_thread_cache, fast_alloc_stats, fast_free, fast_malloc,
    fast_realloc,
};

// ============================================================================
// Config
// ============================================================================
struct Config {
    alloc: String, // "std" or "fast"
    label: String, // display label
    workload: String,
    threads: i32,
    ops: u64, // 0 = workload default
    reps: i32,
    warmup: i32,
    seed: u64,
    json_file: String,
}
impl Default for Config {
    fn default() -> Self {
        Config {
            alloc: "std".into(),
            label: String::new(),
            workload: String::new(),
            threads: 1,
            ops: 0,
            reps: 3,
            warmup: 1,
            seed: 0x9E3779B97F4A7C15,
            json_file: String::new(),
        }
    }
}

// Leaked-once global config: set in main before any workload runs.
static CONFIG_PTR: AtomicUsize = AtomicUsize::new(0);
fn set_config(c: Config) {
    let leaked: &'static Config = Box::leak(Box::new(c));
    CONFIG_PTR.store(leaked as *const Config as usize, Ordering::Release);
}
fn cfg() -> &'static Config {
    unsafe { &*(CONFIG_PTR.load(Ordering::Acquire) as *const Config) }
}

// ============================================================================
// Allocator dispatch (std uses libc malloc/free/realloc so that LD_PRELOAD
// of jemalloc/mimalloc intercepts it exactly as in the C++ suite)
// ============================================================================
// Raw pointers are not Send; the harness hands blocks between threads
// exclusively, so this wrapper is sound.
#[derive(Clone, Copy, PartialEq)]
struct SendPtr(*mut core::ffi::c_void);
unsafe impl Send for SendPtr {}
unsafe impl Sync for SendPtr {}

#[derive(Clone, Copy)]
struct AllocApi {
    malloc: unsafe fn(usize) -> *mut core::ffi::c_void,
    free: unsafe fn(*mut core::ffi::c_void),
    realloc: unsafe fn(*mut core::ffi::c_void, usize) -> *mut core::ffi::c_void,
}
unsafe fn sys_malloc(size: usize) -> *mut core::ffi::c_void {
    libc::malloc(size)
}
unsafe fn sys_free(ptr: *mut core::ffi::c_void) {
    libc::free(ptr)
}
unsafe fn sys_realloc(ptr: *mut core::ffi::c_void, size: usize) -> *mut core::ffi::c_void {
    libc::realloc(ptr, size)
}
static mut API: AllocApi = AllocApi {
    malloc: sys_malloc,
    free: sys_free,
    realloc: sys_realloc,
};
#[inline]
unsafe fn api_malloc(size: usize) -> *mut core::ffi::c_void {
    let api = &*core::ptr::addr_of!(API);
    (api.malloc)(size)
}
#[inline]
unsafe fn api_free(ptr: *mut core::ffi::c_void) {
    let api = &*core::ptr::addr_of!(API);
    (api.free)(ptr)
}
#[inline]
unsafe fn api_realloc(ptr: *mut core::ffi::c_void, size: usize) -> *mut core::ffi::c_void {
    let api = &*core::ptr::addr_of!(API);
    (api.realloc)(ptr, size)
}

fn a_malloc(size: usize) -> *mut core::ffi::c_void {
    unsafe { api_malloc(size) }
}
fn a_free(ptr: *mut core::ffi::c_void) {
    unsafe { api_free(ptr) }
}
fn a_realloc(ptr: *mut core::ffi::c_void, size: usize) -> *mut core::ffi::c_void {
    unsafe { api_realloc(ptr, size) }
}

// ============================================================================
// Fast deterministic RNG (identical sequence for every allocator)
// ============================================================================
struct FastRng(u64);
impl FastRng {
    fn new(seed: u64) -> Self {
        FastRng(if seed == 0 { 1 } else { seed })
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Dist {
    Tiny,      // 1..32
    Realistic, // 60% 8..64 | 30% 65..512 | 9% 513..4096 | 1% 4097..32768
    Uniform4K, // 1..4096
    Thrash,    // 512..1024
    Large,     // 64KB..512KB
}

fn next_size(dist: Dist, rng: &mut FastRng) -> usize {
    match dist {
        Dist::Tiny => 1 + (rng.next() % 32) as usize,
        Dist::Uniform4K => 1 + (rng.next() % 4096) as usize,
        Dist::Thrash => 512 + (rng.next() % 513) as usize,
        Dist::Large => 64 * 1024 + (rng.next() % (448 * 1024 + 1)) as usize,
        Dist::Realistic => {
            let r = rng.next() % 100;
            if r < 60 {
                8 + (rng.next() % 57) as usize
            } else if r < 90 {
                65 + (rng.next() % 448) as usize
            } else if r < 99 {
                513 + (rng.next() % 3584) as usize
            } else {
                4097 + (rng.next() % 28672) as usize
            }
        }
    }
}

// ============================================================================
// Tag store/verify (correctness smoke + anti-elimination)
// ============================================================================
fn tag_store(p: *mut core::ffi::c_void, sz: usize, tag: u64) {
    unsafe {
        if p.is_null() {
            return;
        }
        let bytes = tag.to_le_bytes();
        if sz >= 8 {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), p.cast::<u8>(), 8);
        } else if sz > 0 {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), p.cast::<u8>(), sz);
        }
    }
}
fn tag_verify(p: *mut core::ffi::c_void, sz: usize, tag: u64) -> bool {
    unsafe {
        if p.is_null() {
            return false;
        }
        let bytes = tag.to_le_bytes();
        if sz >= 8 {
            let mut got = [0u8; 8];
            core::ptr::copy_nonoverlapping(p.cast::<u8>(), got.as_mut_ptr(), 8);
            return got == bytes;
        }
        if sz > 0 {
            let mut got = [0u8; 8];
            core::ptr::copy_nonoverlapping(p.cast::<u8>(), got.as_mut_ptr(), sz);
            return got[..sz] == bytes[..sz];
        }
        true
    }
}
#[inline]
fn sink_ptr(p: *mut core::ffi::c_void) {
    static SINK: AtomicUsize = AtomicUsize::new(0);
    SINK.store(p as usize, Ordering::Relaxed);
}

// ============================================================================
// Timing / memory helpers
// ============================================================================
fn now_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}
fn cpu_relax() {
    core::hint::spin_loop();
}
fn current_rss_bytes() -> usize {
    #[cfg(unix)]
    {
        if let Ok(s) = std::fs::read_to_string("/proc/self/statm") {
            let mut it = s.split_whitespace();
            let _total = it.next();
            if let Some(rss) = it.next() {
                if let Ok(pages) = rss.parse::<usize>() {
                    return pages * 4096;
                }
            }
        }
        0
    }
    #[cfg(not(unix))]
    {
        0
    }
}
fn peak_rss_bytes() -> usize {
    #[cfg(unix)]
    unsafe {
        let mut usage: libc::rusage = core::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut usage);
        (usage.ru_maxrss as usize) * 1024
    }
    #[cfg(not(unix))]
    {
        0
    }
}
fn mb(bytes: usize) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}
fn mbf(bytes: f64) -> f64 {
    bytes / (1024.0 * 1024.0)
}

// Allocator-native resident bytes; -1 when unavailable.
fn native_resident_bytes(live_out: &mut f64, cache_out: &mut f64) -> f64 {
    *live_out = -1.0;
    *cache_out = -1.0;
    let g = cfg();
    if g.alloc == "fast" {
        let st = fast_alloc_stats();
        *live_out = st.current_live_bytes as f64;
        *cache_out = st.page_cache_bytes as f64;
        return (st.os_bytes_live + st.page_cache_bytes) as f64;
    }
    -1.0
}

// ============================================================================
// Thread gate (barrier start / done counting)
// ============================================================================
struct GateDone {
    ready: AtomicU32,
    go: AtomicBool,
    done: AtomicU32,
}
impl GateDone {
    fn new() -> Self {
        GateDone {
            ready: AtomicU32::new(0),
            go: AtomicBool::new(false),
            done: AtomicU32::new(0),
        }
    }
    fn arrive(&self) {
        self.ready.fetch_add(1, Ordering::AcqRel);
    }
    fn wait_go(&self) {
        while !self.go.load(Ordering::Acquire) {
            cpu_relax();
        }
    }
    fn mark_done(&self) {
        self.done.fetch_add(1, Ordering::Release);
    }
}

// Runs `body(gd, my_ops, tid)` across `threads` threads; returns wall ns.
fn run_threaded<F>(threads: i32, total_ops: u64, body: &F) -> u64
where
    F: Fn(Option<&GateDone>, u64, u32) + Sync,
{
    if threads <= 1 {
        let t0 = now_ns();
        body(None, total_ops, 0);
        let t1 = now_ns();
        return t1 - t0;
    }
    let gd = GateDone::new();
    std::thread::scope(|s| {
        let share = total_ops / threads as u64;
        let rem = total_ops % threads as u64;
        let gdr: &GateDone = &gd;
        for t in 0..threads {
            let my = share + if (t as u64) < rem { 1 } else { 0 };
            s.spawn(move || body(Some(gdr), my, t as u32));
        }
        while gd.ready.load(Ordering::Acquire) < threads as u32 {
            cpu_relax();
        }
        let t0 = now_ns();
        gd.go.store(true, Ordering::Release);
        while gd.done.load(Ordering::Acquire) < threads as u32 {
            cpu_relax();
        }
        let t1 = now_ns();
        t1 - t0
    })
}

// ============================================================================
// Per-rep result record (same field names as the C++ JSONL)
// ============================================================================
#[derive(Clone)]
struct RepResult {
    ops: u64,
    ns_per_op: f64,
    ops_per_sec: f64,
    p50: f64,
    p99: f64,
    p999: f64, // ns/op (latency workloads, 1 thread); -1 = n/a
    live_bytes: usize,
    rss_start_mb: f64,
    rss_end_mb: f64,
    rss_peak_mb: f64,
    checksum_ok: bool,
    overhead_ratio: f64,
    retained_after_free_mb: f64,
    retained_after_purge_mb: f64,
    alloc_phase_ms: f64,
    free_phase_ms: f64,
    native_resident_mb: f64,
    native_live_mb: f64,
    native_cache_mb: f64,
    extra_a: u64,
    extra_b: u64,
    note: String,
}
impl Default for RepResult {
    fn default() -> Self {
        RepResult {
            ops: 0,
            ns_per_op: 0.0,
            ops_per_sec: 0.0,
            p50: -1.0,
            p99: -1.0,
            p999: -1.0,
            live_bytes: 0,
            rss_start_mb: 0.0,
            rss_end_mb: 0.0,
            rss_peak_mb: 0.0,
            checksum_ok: true,
            overhead_ratio: -1.0,
            retained_after_free_mb: -1.0,
            retained_after_purge_mb: -1.0,
            alloc_phase_ms: -1.0,
            free_phase_ms: -1.0,
            native_resident_mb: -1.0,
            native_live_mb: -1.0,
            native_cache_mb: -1.0,
            extra_a: 0,
            extra_b: 0,
            note: String::new(),
        }
    }
}

// ============================================================================
// Workload: alloc/free pairs (tiny / small-mixed / random-1-4096)
// ============================================================================
fn run_pairs(
    dist: Dist,
    threads: i32,
    ops: u64,
    latency: bool,
    out_batches: &Arc<Mutex<Vec<u64>>>,
) -> RepResult {
    let mut r = RepResult::default();
    r.rss_start_mb = mb(current_rss_bytes());
    const LAT: u64 = 64; // batch size for percentile capture
    let bad_tags = AtomicU64::new(0);
    let seed = cfg().seed;

    let body = |gd: Option<&GateDone>, my_ops: u64, tid: u32| {
        let mut rng = FastRng::new(seed ^ (0x1000193u64.wrapping_mul(tid as u64 + 1)));
        let tag_base = (tid as u64) << 48;
        let mut local_bad: u64 = 0;
        if let Some(gd) = gd {
            gd.arrive();
            gd.wait_go();
        }
        if latency && out_batches.lock().unwrap().is_empty() && gd.is_none() {
            let nbatch = my_ops.div_ceil(LAT);
            for b in 0..nbatch {
                let n = if b + 1 == nbatch {
                    my_ops - b * LAT
                } else {
                    LAT
                };
                let t0 = now_ns();
                for i in 0..n {
                    let sz = next_size(dist, &mut rng);
                    let p = a_malloc(sz);
                    tag_store(p, sz, tag_base | i);
                    sink_ptr(p);
                    if !tag_verify(p, sz, tag_base | i) {
                        local_bad += 1;
                    }
                    a_free(p);
                }
                let t1 = now_ns();
                out_batches.lock().unwrap().push(t1 - t0);
            }
        } else {
            for i in 0..my_ops {
                let sz = next_size(dist, &mut rng);
                let p = a_malloc(sz);
                tag_store(p, sz, tag_base | i);
                sink_ptr(p);
                if !tag_verify(p, sz, tag_base | i) {
                    local_bad += 1;
                }
                a_free(p);
            }
        }
        if local_bad > 0 {
            bad_tags.fetch_add(local_bad, Ordering::Relaxed);
        }
        if let Some(gd) = gd {
            gd.mark_done();
        }
    };

    let wall = run_threaded(threads, ops, &body);
    r.ops = ops;
    r.ns_per_op = wall as f64 / ops as f64;
    r.ops_per_sec = ops as f64 / (wall as f64 / 1e9);
    let sorted = {
        let mut b = out_batches.lock().unwrap().clone();
        b.sort_unstable();
        b
    };
    if latency && threads == 1 && !sorted.is_empty() {
        let v = &sorted;
        let q = |p: f64| v[(p * (v.len() - 1) as f64) as usize] as f64 / LAT as f64;
        r.p50 = q(0.50);
        r.p99 = q(0.99);
        r.p999 = q(0.999);
    }
    r.rss_end_mb = mb(current_rss_bytes());
    r.rss_peak_mb = mb(peak_rss_bytes());
    r.checksum_ok = bad_tags.load(Ordering::Relaxed) == 0;
    r.extra_a = bad_tags.load(Ordering::Relaxed);
    if latency && threads == 1 {
        r.note = "latency-pct".to_string();
    }
    r
}

// ============================================================================
// Workload: ramp (live set ramps 0 -> W -> 0 per cycle)
// ============================================================================
fn run_ramp(threads: i32, ops: u64, width: usize) -> RepResult {
    let mut r = RepResult::default();
    r.rss_start_mb = mb(current_rss_bytes());
    let wp = width / threads as usize;
    let bad_tags = AtomicU64::new(0);
    let seed = cfg().seed;

    let body = |gd: Option<&GateDone>, my_ops: u64, tid: u32| {
        let mut rng = FastRng::new(seed ^ (0x811C9DC5u64.wrapping_mul(tid as u64 + 1)));
        let tag_base = (tid as u64) << 48;
        let mut my_slots = vec![SendPtr(std::ptr::null_mut()); wp];
        let mut my_sizes = vec![0usize; wp];
        if let Some(gd) = gd {
            gd.arrive();
            gd.wait_go();
        }
        let pair_per_cycle = 2 * wp as u64;
        let cycles = (my_ops / pair_per_cycle).max(1);
        let mut local_bad: u64 = 0;
        for _ in 0..cycles {
            for i in 0..wp {
                let sz = next_size(Dist::Realistic, &mut rng);
                let p = a_malloc(sz);
                tag_store(p, sz, tag_base | i as u64);
                my_slots[i] = SendPtr(p);
                my_sizes[i] = sz;
            }
            for i in 0..wp {
                let p = my_slots[i].0;
                if !p.is_null() && !tag_verify(p, my_sizes[i], tag_base | i as u64) {
                    local_bad += 1;
                }
                a_free(p);
                my_slots[i] = SendPtr(std::ptr::null_mut());
            }
        }
        if local_bad > 0 {
            bad_tags.fetch_add(local_bad, Ordering::Relaxed);
        }
        if let Some(gd) = gd {
            gd.mark_done();
        }
    };

    let wall = run_threaded(threads, ops, &body);
    r.ops = ops;
    r.ns_per_op = wall as f64 / ops as f64;
    r.ops_per_sec = ops as f64 / (wall as f64 / 1e9);
    r.live_bytes = 0; // set is empty at rep end
    r.rss_end_mb = mb(current_rss_bytes());
    r.rss_peak_mb = mb(peak_rss_bytes());
    r.checksum_ok = bad_tags.load(Ordering::Relaxed) == 0;
    r.extra_a = bad_tags.load(Ordering::Relaxed);
    r.note = format!(
        "width={} slots, {} cycles/rep",
        width,
        ops / (2 * width as u64)
    );
    r
}

// ============================================================================
// Workload: churn / cache-thrash (constant live set, random replacement)
// ============================================================================
struct ChurnCtx {
    slots: Mutex<Vec<SendPtr>>,
    sizes: Mutex<Vec<usize>>,
    live_bytes: AtomicU64,
    w: usize,
    dist: Dist,
    bad_tags: AtomicU64,
}
impl ChurnCtx {
    fn new(w: usize, dist: Dist) -> Self {
        ChurnCtx {
            slots: Mutex::new(vec![SendPtr(std::ptr::null_mut()); w]),
            sizes: Mutex::new(vec![0usize; w]),
            live_bytes: AtomicU64::new(0),
            w,
            dist,
            bad_tags: AtomicU64::new(0),
        }
    }
}

fn run_churn(ctx: &ChurnCtx, threads: i32, ops: u64, k_per_step: u64) -> RepResult {
    let mut r = RepResult::default();
    r.rss_start_mb = mb(current_rss_bytes());
    let wp = ctx.w / threads as usize;
    let seed = cfg().seed;

    let body = |gd: Option<&GateDone>, my_ops: u64, tid: u32| {
        let mut rng = FastRng::new(seed ^ (0x01000193u64.wrapping_mul(tid as u64 + 1)));
        let tag_base = (tid as u64) << 48;
        let steps = my_ops / k_per_step; // each step = k (free+alloc) pairs
        if let Some(gd) = gd {
            gd.arrive();
            gd.wait_go();
        }
        for _ in 0..steps {
            for _k in 0..k_per_step {
                let i = (rng.next() as usize) % wp + tid as usize * wp;
                let (p, old_sz) = {
                    let slots = ctx.slots.lock().unwrap();
                    (slots[i].0, ctx.sizes.lock().unwrap()[i])
                };
                if !p.is_null() {
                    if !tag_verify(p, old_sz, tag_base | i as u64) {
                        ctx.bad_tags.fetch_add(1, Ordering::Relaxed);
                    }
                    a_free(p);
                    ctx.live_bytes.fetch_sub(old_sz as u64, Ordering::Relaxed);
                    ctx.slots.lock().unwrap()[i] = SendPtr(std::ptr::null_mut());
                }
                let sz = next_size(ctx.dist, &mut rng);
                let q = a_malloc(sz);
                tag_store(q, sz, tag_base | i as u64);
                ctx.slots.lock().unwrap()[i] = SendPtr(q);
                ctx.sizes.lock().unwrap()[i] = sz;
                ctx.live_bytes.fetch_add(sz as u64, Ordering::Relaxed);
            }
        }
        if let Some(gd) = gd {
            gd.mark_done();
        }
    };

    let wall = run_threaded(threads, ops, &body);
    r.ops = ops;
    r.ns_per_op = wall as f64 / ops as f64;
    r.ops_per_sec = ops as f64 / (wall as f64 / 1e9);
    r.live_bytes = ctx.live_bytes.load(Ordering::Relaxed) as usize;
    r.rss_end_mb = mb(current_rss_bytes());
    r.rss_peak_mb = mb(peak_rss_bytes());
    r.checksum_ok = ctx.bad_tags.load(Ordering::Relaxed) == 0;
    r.extra_a = ctx.w as u64;
    r.note = format!(
        "W={} slots, k={}/step, live={:.1}MB, frag(RSS/live)={:.2}",
        ctx.w,
        k_per_step,
        mb(r.live_bytes),
        if r.live_bytes > 0 {
            current_rss_bytes() as f64 / r.live_bytes as f64
        } else {
            0.0
        }
    );
    r
}

// Fill a fresh ChurnCtx (untimed warmup state).
fn churn_fill(ctx: &ChurnCtx, threads: i32) {
    let wp = ctx.w / threads as usize;
    let seed = cfg().seed;
    std::thread::scope(|s| {
        for t in 0..threads {
            s.spawn(move || {
                let mut rng = FastRng::new(seed ^ (0x9E3779B9u64.wrapping_mul(t as u64 + 1)));
                let tag_base = (t as u64) << 48;
                for i in 0..wp {
                    let idx = t as usize * wp + i;
                    let sz = next_size(ctx.dist, &mut rng);
                    let p = a_malloc(sz);
                    tag_store(p, sz, tag_base | idx as u64);
                    ctx.slots.lock().unwrap()[idx] = SendPtr(p);
                    ctx.sizes.lock().unwrap()[idx] = sz;
                    ctx.live_bytes.fetch_add(sz as u64, Ordering::Relaxed);
                }
            });
        }
    });
}

fn churn_teardown(ctx: &ChurnCtx, threads: i32) {
    let wp = ctx.w / threads as usize;
    for t in 0..threads {
        let tag_base = (t as u64) << 48;
        for i in 0..wp {
            let idx = t as usize * wp + i;
            let p = ctx.slots.lock().unwrap()[idx].0;
            if !p.is_null() {
                if !tag_verify(p, ctx.sizes.lock().unwrap()[idx], tag_base | idx as u64) {
                    ctx.bad_tags.fetch_add(1, Ordering::Relaxed);
                }
                a_free(p);
            }
        }
    }
}

// ============================================================================
// Workload: cross-thread (MPSC producers -> consumer)
// ============================================================================

// The cross-thread workload uses one mpsc channel instead of the C++
// original's per-producer SPSC rings (same MPSC producer/consumer shape;
// bounded hand-off is not the differentiator being measured).
fn run_cross_thread(threads: i32, ops: u64) -> RepResult {
    let mut r = RepResult::default();
    r.rss_start_mb = mb(current_rss_bytes());
    if threads <= 1 {
        // degenerate: same thread allocates and frees (documented)
        let mut rng = FastRng::new(cfg().seed ^ 0xC0FFEE);
        let t0 = now_ns();
        for i in 0..ops {
            let sz = next_size(Dist::Realistic, &mut rng);
            let p = a_malloc(sz);
            tag_store(p, sz, i);
            sink_ptr(p);
            a_free(p);
        }
        let t1 = now_ns();
        r.ops = ops;
        r.ns_per_op = (t1 - t0) as f64 / ops as f64;
        r.ops_per_sec = ops as f64 / ((t1 - t0) as f64 / 1e9);
        r.note = "degenerate (same thread alloc+free)".to_string();
        r.rss_end_mb = mb(current_rss_bytes());
        r.rss_peak_mb = mb(peak_rss_bytes());
        return r;
    }

    let (tx, rx) = mpsc::channel::<SendPtr>();
    let rx = Arc::new(Mutex::new(rx));
    let freed_count = Arc::new(AtomicU64::new(0));
    let producers_done = Arc::new(AtomicBool::new(false));
    let checksum_ok = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let p = threads - 1;
    let per_producer = ops / p as u64;
    let total_pushed = p as u64 * per_producer;

    // consumer
    let consumer = {
        let rx = Arc::clone(&rx);
        let freed_count = Arc::clone(&freed_count);
        let producers_done = Arc::clone(&producers_done);
        let checksum_ok = Arc::clone(&checksum_ok);
        std::thread::spawn(move || {
            let mut expect = vec![0u64; p as usize];
            loop {
                let mut progressed = false;
                loop {
                    let got = { rx.lock().unwrap().try_recv() };
                    match got {
                        Ok(ptr) => {
                            // The tag carries the producer id in the high 16
                            // bits and the producer's sequence number in the
                            // low 48: verify the per-producer order.
                            let mut v = [0u8; 8];
                            unsafe {
                                core::ptr::copy_nonoverlapping(
                                    ptr.0.cast::<u8>(),
                                    v.as_mut_ptr(),
                                    8,
                                );
                            }
                            let val = u64::from_le_bytes(v);
                            let producer = (val >> 48) as usize;
                            let n = val & 0x0000_FFFF_FFFF_FFFF;
                            if producer >= p as usize || expect[producer] != n {
                                checksum_ok.store(false, Ordering::Release);
                            } else {
                                expect[producer] += 1;
                            }
                            a_free(ptr.0);
                            freed_count.fetch_add(1, Ordering::Relaxed);
                            progressed = true;
                        }
                        Err(_) => break,
                    }
                }
                if producers_done.load(Ordering::Acquire)
                    && freed_count.load(Ordering::Relaxed) >= total_pushed
                {
                    break;
                }
                if !progressed {
                    cpu_relax();
                }
            }
        })
    };
    // producers
    let mut producers = Vec::new();
    for i in 0..p {
        let tx = tx.clone();
        let seed = cfg().seed ^ (0x85EBCA6Bu64.wrapping_mul(i as u64 + 1));
        producers.push(std::thread::spawn(move || {
            let mut rng = FastRng::new(seed);
            for n in 0..per_producer {
                let mut sz = next_size(Dist::Realistic, &mut rng);
                if sz < 8 {
                    sz = 8;
                }
                let ptr = a_malloc(sz);
                tag_store(ptr, sz, ((i as u64) << 48) | (n & 0x0000_FFFF_FFFF_FFFF));
                while tx.send(SendPtr(ptr)).is_err() {
                    cpu_relax();
                }
            }
        }));
    }
    let t0 = now_ns();
    for pr in producers {
        let _ = pr.join();
    }
    producers_done.store(true, Ordering::Release);
    let _ = consumer.join();
    let t1 = now_ns();

    r.ops = total_pushed;
    r.ns_per_op = (t1 - t0) as f64 / total_pushed as f64;
    r.ops_per_sec = total_pushed as f64 / ((t1 - t0) as f64 / 1e9);
    r.rss_end_mb = mb(current_rss_bytes());
    r.rss_peak_mb = mb(peak_rss_bytes());
    r.checksum_ok = checksum_ok.load(Ordering::Acquire);
    r.note = format!("{} producers + 1 consumer ({} blocks)", p, total_pushed);
    r
}

// ============================================================================
// Workload: thread-churn (threads spawn/exit doing alloc bursts)
// ============================================================================
fn run_thread_churn(threads: i32, ops: u64) -> RepResult {
    let mut r = RepResult::default();
    r.rss_start_mb = mb(current_rss_bytes());
    let burst: u64 = 256; // pairs per spawned thread
    let spawn_rounds = ((ops / burst) / threads as u64).max(1);
    let total_pairs = spawn_rounds * burst * threads as u64;
    let bad_tags = Arc::new(AtomicU64::new(0));
    let seed = cfg().seed;

    let t0 = now_ns();
    for round in 0..spawn_rounds {
        let mut ths = Vec::new();
        for t in 0..threads {
            let bad = Arc::clone(&bad_tags);
            ths.push(std::thread::spawn(move || {
                let mut rng =
                    FastRng::new(seed ^ (0x2545F491u64.wrapping_mul(t as u64 + 1)) ^ round);
                let tag_base = ((t as u64) << 48) | (round << 32);
                let mut local_bad: u64 = 0;
                for i in 0..burst {
                    let sz = next_size(Dist::Realistic, &mut rng);
                    let p = a_malloc(sz);
                    tag_store(p, sz, tag_base | i);
                    if !tag_verify(p, sz, tag_base | i) {
                        local_bad += 1;
                    }
                    a_free(p);
                }
                if local_bad > 0 {
                    bad.fetch_add(local_bad, Ordering::Relaxed);
                }
            }));
        }
        for th in ths {
            let _ = th.join();
        }
    }
    let t1 = now_ns();

    r.ops = total_pairs;
    r.ns_per_op = (t1 - t0) as f64 / total_pairs as f64;
    r.ops_per_sec = total_pairs as f64 / ((t1 - t0) as f64 / 1e9);
    r.checksum_ok = bad_tags.load(Ordering::Relaxed) == 0;
    r.extra_a = spawn_rounds * threads as u64;
    r.rss_end_mb = mb(current_rss_bytes());
    r.rss_peak_mb = mb(peak_rss_bytes());
    r.note = format!("{} spawned threads x {} pairs", r.extra_a, burst);
    r
}

// ============================================================================
// Workload: large (64KB..512KB alloc + touch + free)
// ============================================================================
fn run_large(threads: i32, ops: u64) -> RepResult {
    let mut r = RepResult::default();
    r.rss_start_mb = mb(current_rss_bytes());
    let bad_tags = Arc::new(AtomicU64::new(0));
    let seed = cfg().seed;

    let body = |gd: Option<&GateDone>, my_ops: u64, tid: u32| {
        let mut rng =
            FastRng::new(seed ^ 0x9E3779B9u64 ^ (0x85EBCA6Bu64.wrapping_mul(tid as u64 + 1)));
        let tag_base = (tid as u64) << 48;
        if let Some(gd) = gd {
            gd.arrive();
            gd.wait_go();
        }
        let mut local_bad: u64 = 0;
        for i in 0..my_ops {
            let sz = next_size(Dist::Large, &mut rng);
            let p = a_malloc(sz);
            if !p.is_null() {
                unsafe {
                    // touch first and last cacheline (backs pages, defeats
                    // lazy zero)
                    let c = p.cast::<u8>();
                    *c = tag_base as u8;
                    *c = 0;
                    *c.add(sz - 1) = (tag_base >> 8) as u8;
                    *c.add(sz - 1) = 0;
                }
                tag_store(p, 8, tag_base | i);
                if !tag_verify(p, 8, tag_base | i) {
                    local_bad += 1;
                }
            }
            sink_ptr(p);
            a_free(p);
        }
        if local_bad > 0 {
            bad_tags.fetch_add(local_bad, Ordering::Relaxed);
        }
        if let Some(gd) = gd {
            gd.mark_done();
        }
    };

    let wall = run_threaded(threads, ops, &body);
    r.ops = ops;
    r.ns_per_op = wall as f64 / ops as f64;
    r.ops_per_sec = ops as f64 / (wall as f64 / 1e9);
    r.checksum_ok = bad_tags.load(Ordering::Relaxed) == 0;
    r.rss_end_mb = mb(current_rss_bytes());
    r.rss_peak_mb = mb(peak_rss_bytes());
    r.note = "64KB..512KB, touch-first+last".to_string();
    r
}

// ============================================================================
// Workload: realloc-grow (string/vector-like geometric growth)
// ============================================================================
fn run_realloc_grow(ops: u64) -> RepResult {
    let mut r = RepResult::default();
    r.rss_start_mb = mb(current_rss_bytes());
    let mut bad_tags: u64 = 0;

    let t0 = now_ns();
    let mut done: u64 = 0;
    let mut rng = FastRng::new(cfg().seed ^ 0x5DEECE66D);
    let mut init: usize = 16;
    let mut p = a_malloc(init);
    let mut cur = init;
    tag_store(p, cur, 0xDEADBEEF);

    while done < ops {
        let want = cur + (cur >> 1) + 16; // 1.5x geometric
        if want > 8192 {
            a_free(p);
            init = 16 + (rng.next() % 16) as usize;
            p = a_malloc(init);
            cur = init;
            tag_store(p, cur, 0xDEADBEEF);
            continue;
        }
        let q = a_realloc(p, want);
        if q.is_null() {
            bad_tags += 1;
            break; // OOM -> bail
        }
        p = q;
        cur = want;
        tag_store(p, cur.min(8), 0xDEADBEEF + done);
        if !tag_verify(p, cur.min(8), 0xDEADBEEF + done) {
            bad_tags += 1;
        }
        done += 1;
    }
    a_free(p);
    let t1 = now_ns();

    r.ops = done;
    r.ns_per_op = (t1 - t0) as f64 / done.max(1) as f64;
    r.ops_per_sec = done as f64 / ((t1 - t0) as f64 / 1e9);
    r.checksum_ok = bad_tags == 0;
    r.rss_end_mb = mb(current_rss_bytes());
    r.rss_peak_mb = mb(peak_rss_bytes());
    r.note = "geometric 1.5x growth to 8KB, verify after every step".to_string();
    r
}

// ============================================================================
// Workload: overhead (memory accounting: live set, RSS, retention)
// ============================================================================
fn run_overhead(threads: i32) -> RepResult {
    let mut r = RepResult::default();
    let n: usize = 1_000_000;
    let wp = n / threads as usize;
    let mut slots: Vec<Vec<SendPtr>> = vec![vec![]; threads as usize];
    let mut szs: Vec<Vec<usize>> = vec![vec![]; threads as usize];
    let live = Arc::new(AtomicU64::new(0));
    let bad_tags = Arc::new(AtomicU64::new(0));
    // Pre-size the harness bookkeeping BEFORE capturing the RSS baseline.
    for t in 0..threads as usize {
        slots[t] = vec![SendPtr(std::ptr::null_mut()); wp];
        szs[t] = vec![0usize; wp];
    }
    r.rss_start_mb = mb(current_rss_bytes());
    let seed = cfg().seed;

    let alloc_phase = |slots: &mut Vec<Vec<SendPtr>>, szs: &mut Vec<Vec<usize>>| {
        std::thread::scope(|s| {
            for (t, (st, szt)) in slots.iter_mut().zip(szs.iter_mut()).enumerate() {
                let live = Arc::clone(&live);
                s.spawn(move || {
                    let mut rng = FastRng::new(seed ^ (0x27D4EB2Fu64.wrapping_mul(t as u64 + 1)));
                    let tag_base = (t as u64) << 48;
                    for (i, slot) in st.iter_mut().enumerate() {
                        let sz = next_size(Dist::Realistic, &mut rng);
                        let p = a_malloc(sz);
                        tag_store(p, sz, tag_base | i as u64);
                        *slot = SendPtr(p);
                        szt[i] = sz;
                        live.fetch_add(sz as u64, Ordering::Relaxed);
                    }
                });
            }
        });
    };
    let free_phase = |slots: &mut Vec<Vec<SendPtr>>, szs: &mut Vec<Vec<usize>>| {
        std::thread::scope(|s| {
            for (t, (st, szt)) in slots.iter().zip(szs.iter()).enumerate() {
                let bad = Arc::clone(&bad_tags);
                s.spawn(move || {
                    let tag_base = (t as u64) << 48;
                    for (i, slot) in st.iter().enumerate() {
                        let p = slot.0;
                        if !tag_verify(p, szt[i], tag_base | i as u64) {
                            bad.fetch_add(1, Ordering::Relaxed);
                        }
                        a_free(p);
                    }
                });
            }
        });
    };

    let t0 = now_ns();
    alloc_phase(&mut slots, &mut szs);
    let t1 = now_ns();
    r.alloc_phase_ms = (t1 - t0) as f64 / 1e6;

    let live_mb = mb(live.load(Ordering::Relaxed) as usize);
    let rss_full = mb(current_rss_bytes());
    r.overhead_ratio = if live.load(Ordering::Relaxed) > 0 {
        current_rss_bytes() as f64 / live.load(Ordering::Relaxed) as f64
    } else {
        -1.0
    };
    let (mut nl, mut nc) = (0.0f64, 0.0f64);
    r.native_resident_mb = mbf(native_resident_bytes(&mut nl, &mut nc));
    r.native_live_mb = mbf(nl);
    r.native_cache_mb = mbf(nc);
    r.rss_peak_mb = mb(peak_rss_bytes());

    let t0 = now_ns();
    free_phase(&mut slots, &mut szs);
    let t1 = now_ns();
    r.free_phase_ms = (t1 - t0) as f64 / 1e6;

    r.retained_after_free_mb = mb(current_rss_bytes());
    r.live_bytes = 0;

    // Best-effort return-to-OS: FastAlloc purge vs glibc malloc_trim(0).
    if cfg().alloc == "fast" {
        fast_alloc_purge_thread_cache();
        fast_alloc_purge();
    } else {
        #[cfg(all(unix, target_env = "gnu"))]
        unsafe {
            libc::malloc_trim(0);
        }
    }
    r.retained_after_purge_mb = mb(current_rss_bytes());

    r.ops = n as u64;
    r.ns_per_op = (r.alloc_phase_ms + r.free_phase_ms) * 1e6 / n as f64;
    r.ops_per_sec = n as f64 / ((r.alloc_phase_ms + r.free_phase_ms) / 1e3);
    r.checksum_ok = bad_tags.load(Ordering::Relaxed) == 0;
    r.extra_a = live.load(Ordering::Relaxed);
    r.note = format!(
        "N={} objs, live={:.1}MB, RSS@full={:.1}MB, ratio={:.2}, retained={:.1}MB (post-free) / {:.1}MB (post-purge)",
        n, live_mb, rss_full, r.overhead_ratio, r.retained_after_free_mb, r.retained_after_purge_mb
    );
    r.rss_end_mb = mb(current_rss_bytes());
    r
}

// ============================================================================
// Environment detection
// ============================================================================
fn cpu_model() -> String {
    if let Ok(f) = std::fs::read_to_string("/proc/cpuinfo") {
        for line in f.lines() {
            if let Some(rest) = line.strip_prefix("model name") {
                if let Some(idx) = rest.find(':') {
                    return rest[idx + 1..].trim().to_string();
                }
            }
        }
    }
    "?".to_string()
}

// ============================================================================
// main: argument parsing, dispatch, rep loop, output
// ============================================================================
struct WorkloadDef {
    name: &'static str,
    default_ops: u64,
}
const WORKLOADS: &[WorkloadDef] = &[
    WorkloadDef {
        name: "tiny",
        default_ops: 20_000_000,
    },
    WorkloadDef {
        name: "small-mixed",
        default_ops: 10_000_000,
    },
    WorkloadDef {
        name: "random-1-4096",
        default_ops: 5_000_000,
    },
    WorkloadDef {
        name: "ramp",
        default_ops: 10_000_000,
    },
    WorkloadDef {
        name: "churn",
        default_ops: 10_000_000,
    },
    WorkloadDef {
        name: "cache-thrash",
        default_ops: 5_000_000,
    },
    WorkloadDef {
        name: "cross-thread",
        default_ops: 4_000_000,
    },
    WorkloadDef {
        name: "thread-churn",
        default_ops: 2_000_000,
    },
    WorkloadDef {
        name: "large",
        default_ops: 20_000,
    },
    WorkloadDef {
        name: "realloc-grow",
        default_ops: 5_000_000,
    },
    WorkloadDef {
        name: "overhead",
        default_ops: 1_000_000,
    },
];

fn print_usage() {
    println!(
        "usage: bench_suite --alloc std|fast [--label NAME] --workload NAME\n\
                   [--threads N] [--ops N] [--reps R] [--seed S] [--json FILE]\n\
                   [--warmup N]"
    );
    print!("workloads: ");
    for w in WORKLOADS {
        print!("{} ", w.name);
    }
    println!();
}

fn json_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            _ => o.push(c),
        }
    }
    o
}

fn json_out(reps: &[RepResult], ok: bool) {
    let g = cfg();
    if g.json_file.is_empty() {
        return;
    }
    let mut f = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&g.json_file)
    {
        Ok(f) => f,
        Err(e) => {
            eprintln!("cannot open json file {}: {}", g.json_file, e);
            return;
        }
    };
    let env = if g.alloc == "std" {
        "libc".to_string()
    } else {
        "fastalloc-rs".to_string()
    };
    let _ = write!(
        f,
        "{{\"allocator\":\"{}\",\"label\":\"{}\",\"workload\":\"{}\",\"threads\":{},\"ops\":{},\
         \"cpu\":\"{}\",\"env\":\"{}\",\"checksum_ok\":{},\"reps\":[",
        g.alloc,
        json_escape(&g.label),
        g.workload,
        g.threads,
        reps.first().map(|r| r.ops).unwrap_or(0),
        json_escape(&cpu_model()),
        env,
        ok
    );
    for (i, r) in reps.iter().enumerate() {
        let _ = write!(
            f,
            "{}{{\"ns_per_op\":{:.4},\"ops_per_sec\":{:.1},\"p50\":{:.3},\"p99\":{:.3},\"p999\":{:.3},\
             \"live_bytes\":{},\"rss_start_mb\":{:.2},\"rss_end_mb\":{:.2},\"rss_peak_mb\":{:.2},\
             \"overhead_ratio\":{:.4},\"retained_after_free_mb\":{:.2},\"retained_after_purge_mb\":{:.2},\
             \"alloc_phase_ms\":{:.2},\"free_phase_ms\":{:.2},\"native_resident_mb\":{:.2},\
             \"native_live_mb\":{:.2},\"native_cache_mb\":{:.2},\"extra_a\":{},\"extra_b\":{},\
             \"note\":\"{}\"}}",
            if i == 0 { "" } else { "," },
            r.ns_per_op,
            r.ops_per_sec,
            r.p50,
            r.p99,
            r.p999,
            r.live_bytes,
            r.rss_start_mb,
            r.rss_end_mb,
            r.rss_peak_mb,
            r.overhead_ratio,
            r.retained_after_free_mb,
            r.retained_after_purge_mb,
            r.alloc_phase_ms,
            r.free_phase_ms,
            r.native_resident_mb,
            r.native_live_mb,
            r.native_cache_mb,
            r.extra_a,
            r.extra_b,
            json_escape(&r.note)
        );
    }
    let _ = writeln!(f, "]}}");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut c = Config::default();
    let mut i = 1;
    while i < args.len() {
        let a = args[i].clone();
        let mut next = || -> Option<String> {
            i += 1;
            args.get(i).cloned()
        };
        match a.as_str() {
            "--alloc" => {
                if let Some(v) = next() {
                    c.alloc = v;
                }
            }
            "--label" => {
                if let Some(v) = next() {
                    c.label = v;
                }
            }
            "--workload" => {
                if let Some(v) = next() {
                    c.workload = v;
                }
            }
            "--threads" => {
                if let Some(v) = next() {
                    c.threads = v.parse().unwrap_or(1);
                }
            }
            "--ops" => {
                if let Some(v) = next() {
                    c.ops = v.parse().unwrap_or(0);
                }
            }
            "--reps" => {
                if let Some(v) = next() {
                    c.reps = v.parse().unwrap_or(3);
                }
            }
            "--seed" => {
                if let Some(v) = next() {
                    c.seed = v.parse().unwrap_or(0x9E3779B97F4A7C15);
                }
            }
            "--json" => {
                if let Some(v) = next() {
                    c.json_file = v;
                }
            }
            "--warmup" => {
                if let Some(v) = next() {
                    c.warmup = v.parse().unwrap_or(1);
                }
            }
            "--list" => {
                for w in WORKLOADS {
                    println!("{}", w.name);
                }
                return;
            }
            "-h" | "--help" => {
                print_usage();
                return;
            }
            _ => {
                eprintln!("unknown arg: {}", a);
                print_usage();
                std::process::exit(2);
            }
        }
        i += 1; // advance past the option (and its value, if any)
    }
    if c.workload.is_empty() {
        print_usage();
        std::process::exit(2);
    }
    if c.threads < 1 {
        c.threads = 1;
    }
    if c.alloc == "fast" {
        unsafe {
            API = AllocApi {
                malloc: fast_malloc,
                free: fast_free,
                realloc: fast_realloc,
            };
        }
        if c.label.is_empty() {
            c.label = "FastAlloc".to_string();
        }
    } else if c.label.is_empty() {
        c.label = "std-malloc".to_string();
    }

    set_config(c);
    let g = cfg();

    let def = WORKLOADS.iter().find(|w| w.name == g.workload);
    let Some(def) = def else {
        eprintln!("unknown workload: {}", g.workload);
        print_usage();
        std::process::exit(2);
    };

    let ops = if g.ops != 0 { g.ops } else { def.default_ops };
    let is_overhead = g.workload == "overhead";
    let reps = if is_overhead { 1 } else { g.reps };
    let warmup_reps = if is_overhead { 0 } else { g.warmup.max(0) };

    println!(
        "=== bench_suite | {} | {} | threads={} ops={} reps={} (warmup={}) ===",
        g.label, g.workload, g.threads, ops, reps, warmup_reps
    );
    let _ = std::io::stdout().flush();

    let mut results: Vec<RepResult> = Vec::new();
    let mut all_ok = true;

    // ---- churn family carries a persistent live set across reps ----
    let churn_ctx;
    if g.workload == "churn" || g.workload == "cache-thrash" {
        let w = if g.workload == "churn" {
            100_000
        } else {
            65_536
        };
        let dist = if g.workload == "churn" {
            Dist::Realistic
        } else {
            Dist::Thrash
        };
        churn_ctx = Some(ChurnCtx::new(w, dist));
        churn_fill(churn_ctx.as_ref().unwrap(), g.threads);
    } else {
        churn_ctx = None;
    }

    let mut rep = -warmup_reps;
    while rep < reps {
        let timed = rep >= 0;
        // warmup reps run a tenth of the ops (the overhead workload keeps
        // its full op count: it is its own untimed accounting).
        let rep_ops = if timed || is_overhead {
            ops
        } else {
            ops / 10 + 1
        };

        let k: u64 = 8;

        let r: RepResult = match g.workload.as_str() {
            "tiny" | "small-mixed" | "random-1-4096" => {
                let dist = if g.workload == "tiny" {
                    Dist::Tiny
                } else if g.workload == "random-1-4096" {
                    Dist::Uniform4K
                } else {
                    Dist::Realistic
                };
                let pr = Arc::new(Mutex::new(Vec::new()));
                let latency = g.threads == 1; // percentiles on 1 thread
                run_pairs(dist, g.threads, rep_ops, latency, &pr)
            }
            "ramp" => run_ramp(g.threads, rep_ops, 100_000),
            "churn" | "cache-thrash" => {
                run_churn(churn_ctx.as_ref().unwrap(), g.threads, rep_ops, k)
            }
            "cross-thread" => run_cross_thread(g.threads, rep_ops),
            "thread-churn" => run_thread_churn(g.threads, rep_ops),
            "large" => run_large(g.threads, rep_ops),
            "realloc-grow" => run_realloc_grow(rep_ops),
            "overhead" => run_overhead(g.threads),
            _ => {
                print_usage();
                std::process::exit(2);
            }
        };

        all_ok = all_ok && r.checksum_ok;
        if timed {
            results.push(r.clone());
            println!(
                "  rep{:<3} {:>12.2} ns/op {:>14.1} ops/s   rss={:.1}/{:.1}MB",
                rep, r.ns_per_op, r.ops_per_sec, r.rss_end_mb, r.rss_peak_mb
            );
            if r.p50 > 0.0 {
                println!(
                    "        latency p50={:.2} p99={:.2} p99.9={:.2} ns/op",
                    r.p50, r.p99, r.p999
                );
            }
            if !r.note.is_empty() {
                println!("        {}", r.note);
            }
            let _ = std::io::stdout().flush();
        } else {
            println!("  warmup done ({:.2} ns/op)", r.ns_per_op);
            let _ = std::io::stdout().flush();
        }
        rep += 1;
    }

    // teardown persistent churn set (untimed; verifies + frees everything)
    if let Some(ctx) = &churn_ctx {
        churn_teardown(ctx, g.threads);
        all_ok = all_ok && ctx.bad_tags.load(Ordering::Relaxed) == 0;
        if cfg().alloc == "fast" {
            fast_alloc_purge_thread_cache();
            fast_alloc_purge();
        } else {
            #[cfg(all(unix, target_env = "gnu"))]
            unsafe {
                libc::malloc_trim(0);
            }
        }
    }

    // summary: median ns/op
    if !results.is_empty() {
        let mut v: Vec<f64> = results.iter().map(|r| r.ns_per_op).collect();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let med = v[v.len() / 2];
        println!(
            "--- {} | {} | T={} : median {:.2} ns/op ({:.1} M ops/s) | checksum {} ---",
            cfg().label,
            cfg().workload,
            cfg().threads,
            med,
            1000.0 / med,
            if all_ok { "OK" } else { "FAILED" }
        );
    }

    json_out(&results, all_ok);
    if all_ok {
        std::process::exit(0);
    } else {
        std::process::exit(42);
    }
}
