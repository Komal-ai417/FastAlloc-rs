//! Port of `benchmarks/bench_audit.cpp` — the audit benchmark: latency
//! percentiles per op class (warm vs cold, purge between reps), throughput
//! scaling (threads 1..16, 2M ops/rep, 70/20/10 size mix) and realistic
//! phase-structured workloads, each timed with N reps + CoV + 95% CI.
//!
//! The C++ binary exists in two build variants (default: the FastAlloc
//! explicit API; `-DUSE_GLIBC`: the standard allocator). The Rust port
//! selects the variant at run time instead:
//!
//! USAGE:
//!   bench_audit [--alloc fast|std] [--reps N]   (defaults: fast, 20)
//!
//! `std` uses libc malloc/free/realloc/calloc (so an LD_PRELOAD allocator
//! intercepts it exactly as in the C++ suite) and is labelled `glibc`,
//! exactly like the C++ -DUSE_GLIBC build. Its aligned allocation uses
//! posix-compatible aligned_alloc on Unix and the Rust system allocator
//! on Windows (MSVC has no C11 aligned_alloc), with a provenance-matched
//! free in both cases.

use core::ffi::c_void;
use std::alloc::Layout;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use fastalloc::{
    fast_aligned_alloc, fast_alloc_purge, fast_calloc, fast_free, fast_malloc, fast_realloc,
};

// ---------------------------------------------------------------------------
// Allocator facade (the fa:: namespace of the C++ original)
// ---------------------------------------------------------------------------
struct Fa {
    fast: bool,
}

impl Fa {
    fn name(&self) -> &'static str {
        if self.fast {
            "FastAlloc"
        } else {
            "glibc"
        }
    }

    unsafe fn malloc(&self, n: usize) -> *mut c_void {
        if self.fast {
            fast_malloc(n)
        } else {
            libc::malloc(n)
        }
    }

    unsafe fn free(&self, p: *mut c_void) {
        if self.fast {
            fast_free(p)
        } else {
            libc::free(p)
        }
    }

    unsafe fn realloc(&self, p: *mut c_void, n: usize) -> *mut c_void {
        if self.fast {
            fast_realloc(p, n)
        } else {
            libc::realloc(p, n)
        }
    }

    unsafe fn calloc(&self, a: usize, b: usize) -> *mut c_void {
        if self.fast {
            fast_calloc(a, b)
        } else {
            libc::calloc(a, b)
        }
    }

    unsafe fn aligned_alloc(&self, alignment: usize, n: usize) -> *mut c_void {
        if self.fast {
            fast_aligned_alloc(alignment, n)
        } else {
            #[cfg(unix)]
            {
                // glibc's aligned_alloc pairs with plain free.
                libc::aligned_alloc(alignment, n)
            }
            #[cfg(not(unix))]
            {
                // MSVC has no C11 aligned_alloc; use the Rust system allocator
                // (freed by free_aligned below with the same Layout).
                let n = if n == 0 { 1 } else { n };
                std::alloc::alloc(Layout::from_size_align(n, alignment).unwrap()) as *mut c_void
            }
        }
    }

    unsafe fn free_aligned(&self, p: *mut c_void, alignment: usize, n: usize) {
        if self.fast || cfg!(unix) {
            self.free(p);
        } else if !p.is_null() {
            let n = if n == 0 { 1 } else { n };
            std::alloc::dealloc(p as *mut u8, Layout::from_size_align(n, alignment).unwrap());
        }
    }

    fn purge(&self) {
        if self.fast {
            fast_alloc_purge();
        }
    }
}

// ---------------------------------------------------------------------------
// Clock: high-resolution monotonic nanoseconds (the steady_clock of the
// C++ original; only deltas are used, so a base Instant is sufficient).
// ---------------------------------------------------------------------------
fn now_ns() -> f64 {
    use std::sync::OnceLock;
    static BASE: OnceLock<Instant> = OnceLock::new();
    BASE.get_or_init(Instant::now).elapsed().as_nanos() as f64
}

// ---------------------------------------------------------------------------
// Rep statistics (mean, CoV, CI95, min, max) — identical formulas
// ---------------------------------------------------------------------------
struct RepStats {
    mean: f64,
    cov: f64,
    ci95: f64,
    min: f64,
    max: f64,
}

fn summarize(xs: &mut [f64]) -> RepStats {
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mut s = 0.0;
    let mut s2 = 0.0;
    for &x in xs.iter() {
        s += x;
        s2 += x * x;
    }
    let n = xs.len() as f64;
    let mean = s / n;
    let var = if xs.len() > 1 {
        (s2 - n * mean * mean) / (xs.len() - 1) as f64
    } else {
        0.0
    };
    let sd = if var > 0.0 { var.sqrt() } else { 0.0 };
    let cov = if mean > 0.0 { sd / mean } else { 0.0 };
    // 95% CI, t(0.975, df=19) = 2.093 (n=20); general approximation
    let t = if xs.len() == 20 { 2.093 } else { 2.0 };
    RepStats {
        mean,
        cov,
        ci95: t * sd / n.sqrt(),
        min: xs[0],
        max: xs[xs.len() - 1],
    }
}

fn print_pct(tag: &str, lat: &mut [f64]) {
    if lat.is_empty() {
        // C++ indexes lat.front() unguarded; an empty set means every op
        // OOM'd — report it instead of tripping the bounds check.
        println!("  {tag:<14} n=0 (all OOM)");
        return;
    }
    lat.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let q = |p: f64| lat[(p * (lat.len() - 1) as f64) as usize];
    let s: f64 = lat.iter().sum();
    println!(
        "  {tag:<14} n={} mean={:7.1}ns p50={:7.1} p90={:7.1} p99={:7.1} p99.9={:8.1} max={:9.1}",
        lat.len(),
        s / lat.len() as f64,
        q(0.50),
        q(0.90),
        q(0.99),
        q(0.999),
        lat[lat.len() - 1]
    );
}

// ---------------------------------------------------------------------------
// [17] Latency percentiles per op class, warm vs cold (purge between reps)
// ---------------------------------------------------------------------------
fn latency_suite(fa: &Fa, cold: bool, reps: usize) {
    let mode = if cold {
        "COLD(purge-between-reps)"
    } else {
        "WARM"
    };
    let jobs: [(&str, usize); 6] = [
        ("malloc(16)", 16),
        ("malloc(64)", 64),
        ("malloc(256)", 256),
        ("malloc(8176)", 8176),
        ("malloc(64KB)", 64 * 1024),
        ("malloc(1MB)", 1 << 20),
    ];
    for (name, size) in jobs {
        let mut lat: Vec<f64> = Vec::with_capacity(40000);
        for _ in 0..reps {
            if cold {
                fa.purge();
            }
            for _ in 0..2000 {
                let t0 = now_ns();
                let p = unsafe { fa.malloc(size) };
                let t1 = now_ns();
                if p.is_null() {
                    println!("  {name:<14} OOM");
                    break;
                }
                lat.push(t1 - t0);
                unsafe { fa.free(p) };
            }
        }
        print_pct(&format!("{name} {mode}"), &mut lat);
    }

    // realloc + calloc + aligned latency (single size each, warm); the
    // C++ original hardcodes half the rep count here.
    let sub_reps = (reps / 2).max(2);
    let mut rl: Vec<f64> = Vec::new();
    let mut cl: Vec<f64> = Vec::new();
    let mut al: Vec<f64> = Vec::new();
    for _ in 0..sub_reps {
        for _ in 0..2000 {
            unsafe {
                let p = fa.malloc(64);
                let t0 = now_ns();
                let q = fa.realloc(p, 128);
                let t1 = now_ns();
                if !q.is_null() {
                    rl.push(t1 - t0);
                    fa.free(q);
                } else {
                    fa.free(p);
                }
            }
        }
    }
    for _ in 0..sub_reps {
        for _ in 0..2000 {
            let t0 = now_ns();
            let p = unsafe { fa.calloc(8, 64) };
            let t1 = now_ns();
            if !p.is_null() {
                cl.push(t1 - t0);
                unsafe { fa.free(p) };
            }
        }
    }
    for _ in 0..sub_reps {
        for _ in 0..2000 {
            let t0 = now_ns();
            let p = unsafe { fa.aligned_alloc(256, 512) };
            let t1 = now_ns();
            if !p.is_null() {
                al.push(t1 - t0);
                unsafe { fa.free_aligned(p, 256, 512) };
            }
        }
    }
    print_pct("realloc(64->128)", &mut rl);
    print_pct("calloc(8x64)", &mut cl);
    print_pct("aligned(256,512)", &mut al);
}

// ---------------------------------------------------------------------------
// [18] Throughput scaling: threads 1..16, mixed sizes, N reps of 2M ops
// ---------------------------------------------------------------------------
fn throughput_run(fa: &Fa, threads: usize, total_ops: usize) -> f64 {
    let done = AtomicUsize::new(0);
    let t0 = Instant::now();
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                let mut local: usize = 0;
                loop {
                    let mut claim = 64usize;
                    let want = done.fetch_add(claim, Ordering::Relaxed);
                    if want >= total_ops {
                        break;
                    }
                    if want + claim > total_ops {
                        claim = total_ops - want;
                    }
                    for _ in 0..claim {
                        let sz = if local % 10 < 7 {
                            16 + (local % 8) * 32 // 70% small
                        } else if local % 10 < 9 {
                            256 + (local % 64) * 64 // 20% mid
                        } else {
                            8177 + (local % 32) * 4096 // 10% large
                        };
                        let p = unsafe { fa.malloc(sz) };
                        if !p.is_null() {
                            unsafe { fa.free(p) };
                        }
                        local += 1;
                    }
                }
            });
        }
    });
    let el = t0.elapsed().as_secs_f64();
    total_ops as f64 / el / 1e6 // Mops/s
}

fn scaling_suite(fa: &Fa, reps: usize) {
    for th in [1usize, 2, 4, 8, 16] {
        let mut runs: Vec<f64> = Vec::with_capacity(reps);
        for _ in 0..reps {
            runs.push(throughput_run(fa, th, 2_000_000));
        }
        let st = summarize(&mut runs);
        println!(
            "  threads={th:<3} mean={:7.3} Mops/s (min={:.3} max={:.3}) CoV={:.3} CI95=[{:.3},{:.3}] ({})",
            st.mean,
            st.min,
            st.max,
            st.cov,
            st.mean - st.ci95,
            st.mean + st.ci95,
            fa.name()
        );
    }
}

// ---------------------------------------------------------------------------
// [20] Realistic workloads (single-threaded, phase-structured)
// ---------------------------------------------------------------------------
fn web_server_run(fa: &Fa) {
    // request objects: 64-512B, live for the "request", freed at end; 4KB logs
    let mut req: Vec<*mut c_void> = Vec::new();
    for r in 0..4000usize {
        unsafe {
            let hdr = fa.malloc(64 + (r % 5) * 64); // headers 64..320
            let body = fa.malloc(128 + (r % 7) * 64); // bodies 128..512
            let log = fa.malloc(4096); // per-request log line
            if !hdr.is_null() && !body.is_null() && !log.is_null() {
                req.push(hdr);
                req.push(body);
                req.push(log);
            }
        }
    }
    for &p in &req {
        unsafe { fa.free(p) };
    }
}

fn compiler_run(fa: &Fa) {
    // phases: allocate AST nodes (32-256B) with cross-references, then a big
    // symbol-table burst, then free in two waves (scope exit pattern)
    let mut ast: Vec<*mut c_void> = Vec::new();
    for i in 0..30000usize {
        unsafe { ast.push(fa.malloc(32 + (i % 8) * 32)) };
    }
    let mut syms: Vec<*mut c_void> = Vec::new();
    for i in 0..2000usize {
        unsafe { syms.push(fa.malloc(256 + (i % 64) * 64)) };
    }
    unsafe {
        for i in (0..ast.len()).step_by(2) {
            fa.free(ast[i]); // inner scope
        }
        for i in (1..ast.len()).step_by(2) {
            fa.free(ast[i]); // outer scope
        }
        for &p in &syms {
            fa.free(p);
        }
    }
}

fn database_run(fa: &Fa) {
    // page cache: uniform 4KB pages, 1MB sort buffers occasionally
    let mut pages: Vec<*mut c_void> = Vec::new();
    for _ in 0..8000 {
        unsafe { pages.push(fa.malloc(4096)) };
    }
    for _ in 0..64 {
        unsafe {
            let b = fa.malloc(1 << 20);
            if !b.is_null() {
                std::ptr::write_bytes(b as *mut u8, 0, 4096);
                fa.free(b);
            }
        }
    }
    for &p in &pages {
        unsafe { fa.free(p) };
    }
}

fn hft_run(fa: &Fa) {
    // hot path: fixed-size alloc/free pairs, same size every time (cache-max)
    for _ in 0..200_000 {
        unsafe {
            let p = fa.malloc(128);
            if !p.is_null() {
                *(p as *mut u8) = 1;
                fa.free(p);
            }
        }
    }
}

fn workload_suite(fa: &Fa, reps: usize) {
    type WorkloadFn = for<'a> fn(&'a Fa);
    let workloads: [(&str, WorkloadFn); 4] = [
        ("web-server", web_server_run),
        ("compiler", compiler_run),
        ("database", database_run),
        ("hft-hotpath", hft_run),
    ];
    for (name, run) in workloads {
        let mut times: Vec<f64> = Vec::with_capacity(reps);
        for _ in 0..reps {
            let t0 = now_ns();
            run(fa);
            times.push((now_ns() - t0) / 1e6); // ms
        }
        let st = summarize(&mut times);
        println!(
            "  {name:<12} mean={:8.3} ms (min={:.3} max={:.3}) CoV={:.3} CI95=[{:.3},{:.3}] ({})",
            st.mean,
            st.min,
            st.max,
            st.cov,
            st.mean - st.ci95,
            st.mean + st.ci95,
            fa.name()
        );
    }
}

// ---------------------------------------------------------------------------
fn main() {
    let mut fa = Fa { fast: true };
    let mut reps = 20usize;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--alloc" => {
                if let Some(v) = args.next() {
                    match v.as_str() {
                        "fast" => fa.fast = true,
                        "std" => fa.fast = false,
                        _ => {
                            eprintln!("invalid --alloc value: {v} (fast|std)");
                            std::process::exit(2);
                        }
                    }
                } else {
                    eprintln!("--alloc needs a value (fast|std)");
                    std::process::exit(2);
                }
            }
            "--reps" => {
                if let Some(v) = args.next() {
                    match v.parse::<usize>() {
                        Ok(n) if n >= 2 => reps = n,
                        _ => {
                            eprintln!("invalid --reps value: {v} (>= 2)");
                            std::process::exit(2);
                        }
                    }
                } else {
                    eprintln!("--reps needs a value (>= 2)");
                    std::process::exit(2);
                }
            }
            other => {
                eprintln!("unknown argument: {other}");
                eprintln!("usage: bench_audit [--alloc fast|std] [--reps N]");
                std::process::exit(2);
            }
        }
    }

    println!(
        "=== {} audit benchmark ({reps} reps, CoV, 95% CI) ===",
        fa.name()
    );
    println!("--- [17] latency percentiles, WARM ---");
    latency_suite(&fa, false, reps);
    println!("--- [17] latency percentiles, COLD ---");
    latency_suite(&fa, true, reps);
    println!("--- [18] throughput scaling (2M ops/rep, 70/20/10 size mix) ---");
    scaling_suite(&fa, reps);
    println!("--- [20] realistic workloads ---");
    workload_suite(&fa, reps);
    println!("=== end {} ===", fa.name());
}
