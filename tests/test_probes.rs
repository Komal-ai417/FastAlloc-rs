//! Runner for the probe programs (port of the CMake ctest registration of
//! `scripts/probe_*.cpp`): standalone executables, one narrow question
//! each, that end with exit code 0 when the answer is as contracted.
//!
//! A few probes run more than once, with command-line arguments that change
//! the conditions under test (the FASTALLOC_PAGE_CACHE_MB parser rejects
//! values whose megabyte product wraps, and the split cap holds under
//! several limits) — exactly the variants CMakeLists.txt registers.
//!
//! They cover what a unit test inside one process cannot: sizes at the
//! edge of what an allocation can represent, statistics that balance
//! under threads, and page-cache limits read from the environment in a
//! fresh process.

fn run_probe(name: &str, args: &[&str]) {
    let bin = env!("CARGO_BIN_EXE_probe_realloc_overflow");
    // env! gives one path; derive the sibling binaries from it.
    let dir = std::path::Path::new(bin)
        .parent()
        .expect("probe binary directory");
    let path = dir.join(name);
    let out = std::process::Command::new(&path)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("running {name}: {e}"));
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    print!("{stdout}{stderr}");
    assert!(
        out.status.success(),
        "{name} {args:?} exited with {}; see its output above",
        out.status
    );
    assert!(
        stdout.contains("PROBE-DONE"),
        "{name} {args:?} did not print PROBE-DONE"
    );
}

#[test]
fn probe_realloc_overflow() {
    run_probe("probe_realloc_overflow", &[]);
}

#[test]
fn probe_boundary() {
    run_probe("probe_boundary", &[]);
}

#[test]
fn probe_sibling_sizes() {
    run_probe("probe_sibling_sizes", &[]);
}

#[test]
fn probe_calloc() {
    run_probe("probe_calloc", &[]);
}

#[test]
fn probe_aligned() {
    run_probe("probe_aligned", &[]);
}

#[test]
fn probe_env_overflow() {
    // FASTALLOC_PAGE_CACHE_MB is read once per process, so each value
    // needs its own: the control run without the variable, then four
    // values the parser must reject: 2^44 and 2^48, whose byte products
    // wrap to zero; 2^44 + 1, whose byte product wraps to a small number;
    // and one above the accepted range.
    run_probe("probe_env_overflow", &[]);
    run_probe("probe_env_overflow", &["17592186044416"]);
    run_probe("probe_env_overflow", &["17592186044417"]);
    run_probe("probe_env_overflow", &["281474976710656"]);
    run_probe("probe_env_overflow", &["1099511627777"]);
}

#[test]
fn probe_stats() {
    run_probe("probe_stats", &[]);
}

#[test]
fn probe_stats4() {
    run_probe("probe_stats4", &[]);
}

#[test]
fn probe_remaining() {
    run_probe("probe_remaining", &[]);
}

#[test]
fn probe_split_cap() {
    // The limit is read once per process. 4 MB is small enough for the
    // probe's splits to reach it; 256 MB is never reached and shows that a
    // large accepted value leaves the cache and the purge working.
    run_probe("probe_split_cap", &[]);
    run_probe("probe_split_cap", &["4"]);
    run_probe("probe_split_cap", &["256"]);
}
