//! Port of `tests/test_file_access.cpp` — what the library asks the
//! operating system for, seen from outside.
//!
//! This binary is linked with the linker's `--wrap` option on the file
//! entry calls (see `build.rs`), so every file the library opens is
//! counted here, and a request for `/proc/cpuinfo` can be answered with a
//! text of this test's choosing.
//!
//! Both properties hold from the first allocation on, and the test harness
//! itself has usually used the allocator by the time a test body runs, so
//! each case runs in a fresh child process: this executable re-runs
//! itself with `--child <case>`, and the parent checks how that child
//! ended. A case that ends by a signal shows up as a failure, not a core
//! dump (RLIMIT_CORE is set to 0, as in the C++ original).
//!
//! Linux only (GNU-style linker feature), mirroring the C++ target that
//! exists on Linux only.

// Linux only, as the module doc records: the linker's --wrap feature this
// probe is built around (see build.rs) exists on GNU linkers only, and the
// C++ CMake target exists on Linux only. On other platforms the binary
// builds to a stub that exits 0; nothing runs it there (its runner,
// tests/test_file_access.rs, compiles to nothing outside Linux).

#[cfg(target_os = "linux")]
mod linux_probe {
    use core::ffi::{c_char, c_int, c_void, CStr};
    use std::process::Command;

    use fastalloc::{
        fast_aligned_alloc, fast_alloc_purge_thread_cache, fast_calloc, fast_free, fast_free_sized,
        fast_malloc, fast_realloc,
    };

    // Calls the library made to the file entry points, answered by the wrappers
    // at the end of this file.
    static G_FOPEN_CALLS: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
    static G_OPEN_CALLS: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
    static G_OPENAT_CALLS: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

    // Text with which a request for /proc/cpuinfo is answered: a CPU that
    // reports support for 5-level paging, as far as the kernel is concerned.
    const K_FIVE_LEVEL_CPUINFO: &[u8] =
        b"processor\t: 0\nflags\t\t: fpu vme de pse tsc msr pae mce cx8 apic sep mtrr pge mca cmov pat \
           pse36 clflush mmx fxsr sse sse2 ht syscall nx pdpe1gb rdtscp lm constant_tsc \
           arch_perfmon rep_good nopl xtopology cpuid tsc_known_freq pni pclmulqdq ssse3 \
           fma cx16 pcid sse4_1 sse4_2 x2apic movbe popcnt aes xsave avx f16c rdrand \
           hypervisor lahf_lm abm 3dnowprefetch invpcid_single la57\n";

    // Whether /proc/cpuinfo is answered with K_FIVE_LEVEL_CPUINFO.
    static G_ANSWER_CPUINFO: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    fn fopen_calls() -> i32 {
        G_FOPEN_CALLS.load(std::sync::atomic::Ordering::Relaxed)
    }
    fn open_calls() -> i32 {
        G_OPEN_CALLS.load(std::sync::atomic::Ordering::Relaxed)
    }
    fn openat_calls() -> i32 {
        G_OPENAT_CALLS.load(std::sync::atomic::Ordering::Relaxed)
    }
    fn file_calls() -> i32 {
        fopen_calls() + open_calls() + openat_calls()
    }

    // Exercises every path that obtains memory from the operating system: small
    // blocks out of slabs, large blocks, a large realloc that grows, an
    // over-aligned and a zeroed allocation, and a second thread. A few pointers
    // that are no blocks are freed along the way. Returns 0 when every
    // allocation succeeded.
    fn exercise_the_allocator() -> i32 {
        unsafe {
            for i in 0..5000i32 {
                let p = fast_malloc(200);
                if p.is_null() {
                    return 1;
                }
                fast_free(p);
                if i % 1000 == 999 {
                    fast_alloc_purge_thread_cache();
                }
            }
            let mut big = fast_malloc(3usize << 20);
            if big.is_null() {
                return 1;
            }
            big = fast_realloc(big, 5usize << 20);
            if big.is_null() {
                return 1;
            }
            fast_free(big);

            let over_aligned = fast_aligned_alloc(4096, 1000);
            if over_aligned.is_null() {
                return 1;
            }
            fast_free(over_aligned);

            let zeroed = fast_calloc(64, 300);
            if zeroed.is_null() {
                return 1;
            }
            fast_free(zeroed);

            let regrown = fast_realloc(fast_malloc(9000), 2000);
            if regrown.is_null() {
                return 1;
            }
            fast_free(regrown);

            let mut thread_failed = false;
            std::thread::scope(|s| {
                s.spawn(|| {
                    for _ in 0..2000usize {
                        let p = fast_malloc(120);
                        if p.is_null() {
                            thread_failed = true;
                            return;
                        }
                        fast_free(p);
                    }
                });
            });
            if thread_failed {
                return 1;
            }

            let live = fast_malloc(64);
            if live.is_null() {
                return 1;
            }
            fast_free(core::ptr::null_mut());
            fast_free(0x10usize as *mut c_void);
            fast_free((live as *mut u8).add(8).cast());
            fast_free((1usize << 56) as *mut c_void);
            fast_free(live);
            0
        }
    }

    // The library's whole life cycle runs without a single file being opened.
    fn case_no_file() -> i32 {
        let failed = exercise_the_allocator();
        let calls = file_calls();
        println!(
            "FILE-CALLS fopen={} open={} openat={}",
            fopen_calls(),
            open_calls(),
            openat_calls()
        );
        i32::from(failed != 0 || calls != 0)
    }

    // Where the operating system keeps its mappings below 2^47, an address at
    // that mark is no block whatever a CPU reports about its paging capability:
    // it is rejected without anything being read through it, and no file is
    // consulted.
    fn case_paging_capability() -> i32 {
        unsafe {
            G_ANSWER_CPUINFO.store(true, std::sync::atomic::Ordering::Relaxed);
            let high = 1usize << 47;
            fast_free(high as *mut c_void);
            fast_free_sized(high as *mut c_void, 64);
            *libc::__errno_location() = 0;
            let rejected = i32::from(
                fast_realloc(high as *mut c_void, 128).is_null()
                    && *libc::__errno_location() == libc::EINVAL,
            );

            // The process is still in working order afterwards.
            let ordinary = libc::malloc(64);
            let malloc_failed = i32::from(ordinary.is_null());
            libc::free(ordinary);

            let calls = file_calls();
            println!("PAGING-CAPABILITY rejected={rejected} file-calls={calls}");
            if rejected == 1 && calls == 0 && malloc_failed == 0 {
                0
            } else {
                1
            }
        }
    }

    fn run_case(name: &str) -> i32 {
        match name {
            "io" => case_no_file(),
            "paging" => case_paging_capability(),
            _ => 2,
        }
    }

    fn self_path() -> std::path::PathBuf {
        std::fs::read_link("/proc/self/exe").expect("readlink /proc/self/exe")
    }

    // Runs one case in a fresh child process and returns its wait status.
    fn run_child(name: &str) -> Option<std::process::ExitStatus> {
        Command::new(self_path())
            .arg("--child")
            .arg(name)
            .status()
            .ok()
    }

    fn describe_status(status: &std::process::ExitStatus) -> String {
        format!("{status}")
    }

    // A case that ends by a signal has to show up as a failed test, not leave a
    // core dump behind.
    fn no_core_dumps() {
        unsafe {
            let limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            libc::setrlimit(libc::RLIMIT_CORE, &limit);
        }
    }

    pub fn run() {
        no_core_dumps();
        let args: Vec<String> = std::env::args().collect();
        if args.len() == 3 && args[1] == "--child" {
            std::process::exit(run_case(&args[2]));
        }

        // Parent mode: run both cases in fresh children, and fail unless each
        // child exited with code 0 (the C++ original expresses the same thing
        // as gtest cases asserting on the child's wait status).
        let mut failures = 0;
        for case in ["io", "paging"] {
            match run_child(case) {
                Some(status) => {
                    let ok = status.success();
                    println!("case {case}: {}", describe_status(&status));
                    if !ok {
                        failures += 1;
                    }
                }
                None => {
                    println!("case {case}: could not be run");
                    failures += 1;
                }
            }
        }
        if failures == 0 {
            println!("FILE-ACCESS-OK");
        }
        std::process::exit(failures);
    }

    // The wrappers the linker puts in place of fopen, open and openat for every
    // caller of this executable. They count the calls and answer a request for
    // /proc/cpuinfo with a text of this test's choosing when asked to.
    //
    // Variadic extern declarations are not available on stable Rust (the
    // `c_variadic` feature is nightly-only), so the open/openat wrappers take
    // a fixed third/fourth `mode` parameter: under the SysV ABI the optional
    // mode argument travels in a register the caller has already filled when
    // it passed one, so forwarding it is exact — and when no mode was passed
    // the callee only reads it for O_CREAT, which implies a mode was passed.
    // (The C++ original extracts it through <cstdarg> to the same effect.)
    unsafe extern "C" {
        fn __real_fopen(path: *const c_char, mode: *const c_char) -> *mut libc::FILE;
        #[allow(clippy::missing_safety_doc)]
        fn __real_open(path: *const c_char, flags: c_int, mode: c_int) -> c_int;
        #[allow(clippy::missing_safety_doc)]
        fn __real_openat(dirfd: c_int, path: *const c_char, flags: c_int, mode: c_int) -> c_int;
    }

    #[no_mangle]
    unsafe extern "C" fn __wrap_fopen(path: *const c_char, mode: *const c_char) -> *mut libc::FILE {
        G_FOPEN_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if G_ANSWER_CPUINFO.load(std::sync::atomic::Ordering::Relaxed)
            && !path.is_null()
            && CStr::from_ptr(path).to_bytes() == b"/proc/cpuinfo"
        {
            // fmemopen equivalent: a memfd carrying the chosen text, handed out
            // as a FILE* readable by the caller.
            let fd = libc::memfd_create(c"fastalloc-cpuinfo".as_ptr(), 0);
            if fd >= 0 {
                let mut off = 0usize;
                while off < K_FIVE_LEVEL_CPUINFO.len() {
                    let n = libc::write(
                        fd,
                        K_FIVE_LEVEL_CPUINFO.as_ptr().add(off).cast(),
                        K_FIVE_LEVEL_CPUINFO.len() - off,
                    );
                    if n <= 0 {
                        break;
                    }
                    off += n as usize;
                }
                libc::lseek(fd, 0, libc::SEEK_SET);
                let f = libc::fdopen(fd, c"r".as_ptr());
                if !f.is_null() {
                    return f;
                }
                libc::close(fd);
            }
        }
        __real_fopen(path, mode)
    }

    #[no_mangle]
    unsafe extern "C" fn __wrap_open(path: *const c_char, flags: c_int, mode: c_int) -> c_int {
        G_OPEN_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        __real_open(path, flags, mode)
    }

    #[no_mangle]
    unsafe extern "C" fn __wrap_openat(
        dirfd: c_int,
        path: *const c_char,
        flags: c_int,
        mode: c_int,
    ) -> c_int {
        G_OPENAT_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        __real_openat(dirfd, path, flags, mode)
    }
}

#[cfg(target_os = "linux")]
fn main() {
    linux_probe::run();
}

#[cfg(not(target_os = "linux"))]
fn main() {
    println!("file_access_probe: linux-only (linker --wrap); nothing to do");
}
