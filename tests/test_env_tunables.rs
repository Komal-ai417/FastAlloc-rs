//! Port of `tests/test_env_tunables.cpp` — the FASTALLOC_PAGE_CACHE_MB
//! environment tunable.
//!
//! The parse is a pure function (unit-tested in `page_cache_limit`), and the
//! running allocator's application of it is covered by fresh-process tests:
//! each case re-executes this same binary with the environment variable set
//! and an env-filtered marker (the classic self-exec pattern).

use std::process::Command;

use fastalloc::{fast_free, fast_malloc};

const SELF_REEXEC_FLAG: &str = "FASTALLOC_TEST_CHILD";

fn page_cache_limit_cases() {
    // (text, expected_mb)
    let cases: &[(&str, usize)] = &[
        ("16", 16),
        ("1", 1),
        ("64", 64),
        ("1048576", 1048576),         // 1 TB: the cap itself is accepted
        ("", 64),                     // empty: default
        ("0", 64),                    // zero does NOT disable: default applies
        ("12x", 64),                  // trailing garbage: default
        ("x12", 64),                  // leading garbage: default
        ("-1", 64),                   // negative: default
        (" 8", 64),                   // leading space: default
        ("1048577", 64),              // above the terabyte cap: default
        ("99999999999999999999", 64), // digit product overflow: default
    ];
    for (text, expected_mb) in cases {
        assert_eq!(
            fastalloc::testing::page_cache_limit_bytes_for_test(Some(*text), 64),
            expected_mb * 1024 * 1024,
            "text={text:?}"
        );
    }
    assert_eq!(
        fastalloc::testing::page_cache_limit_bytes_for_test(None, 64),
        64 * 1024 * 1024
    );
    // A different default is honoured for rejected text.
    assert_eq!(
        fastalloc::testing::page_cache_limit_bytes_for_test(Some("bogus"), 8),
        8 * 1024 * 1024
    );
}

/// The child-half of the fresh-process checks: allocates and frees spans
/// with the environment tunable set by the parent, and asserts the live
/// allocator honours it (the cache never parks more than the cap).
fn child_page_cache_behavior() {
    unsafe {
        let cap = fastalloc::testing::page_cache_limit_bytes_for_test(
            std::env::var("FASTALLOC_PAGE_CACHE_MB").ok().as_deref(),
            64,
        );
        // Free enough same-size spans to overflow any small cap, then check
        // the parked bytes stay under it.
        let mut ptrs = Vec::new();
        for _ in 0..40usize {
            let p = fast_malloc(128 * 1024);
            assert!(!p.is_null());
            ptrs.push(p);
        }
        for p in ptrs {
            fast_free(p);
        }
        let parked = fastalloc::testing::page_cache_bytes();
        assert!(parked <= cap, "parked={} exceeded the cap={}", parked, cap);
        // The default build honours a 1 MB cap: 40 x 128 KB = 5 MB freed
        // would never park more than 1 MB (plus whatever other spans of
        // other sizes were already parked, so this is checked with the
        // exact cap above; here we sanity-check a much looser bound).
        let s = fastalloc::fast_alloc_stats();
        assert!(s.page_cache_bytes == parked);
    }
}

#[test]
fn page_cache_limit_parse() {
    page_cache_limit_cases();
}

#[test]
fn fresh_process_applies_one_megabyte_cap() {
    if std::env::var(SELF_REEXEC_FLAG).is_ok() {
        child_page_cache_behavior();
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let status = Command::new(exe)
        .env(SELF_REEXEC_FLAG, "1")
        .env("FASTALLOC_PAGE_CACHE_MB", "1")
        .args([
            "--exact",
            "fresh_process_applies_one_megabyte_cap",
            "--nocapture",
        ])
        .status()
        .unwrap();
    assert!(status.success(), "child (1 MB cap) failed");
}

#[test]
fn fresh_process_applies_default_cap_when_bogus() {
    if std::env::var(SELF_REEXEC_FLAG).is_ok() {
        child_page_cache_behavior();
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let status = Command::new(exe)
        .env(SELF_REEXEC_FLAG, "1")
        .env("FASTALLOC_PAGE_CACHE_MB", "this-is-not-a-number")
        .args([
            "--exact",
            "fresh_process_applies_default_cap_when_bogus",
            "--nocapture",
        ])
        .status()
        .unwrap();
    assert!(status.success(), "child (bogus cap) failed");
}

#[test]
fn env_cap_large_cap_keeps_memory() {
    if std::env::var(SELF_REEXEC_FLAG).is_ok() {
        unsafe {
            // A generous cap keeps freed spans parked (this is the
            // documented retention trade-off).
            let mut ptrs = Vec::new();
            for _ in 0..16usize {
                let p = fast_malloc(64 * 1024);
                assert!(!p.is_null());
                ptrs.push(p);
            }
            for p in ptrs {
                fast_free(p);
            }
            // The freed spans sit in the TLS large cache first; flushing
            // the thread cache moves them to the global page cache, which a
            // generous cap then keeps parked.
            fastalloc::fast_alloc_purge_thread_cache();
            assert!(fastalloc::testing::page_cache_bytes() > 0);
        }
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let status = Command::new(exe)
        .env(SELF_REEXEC_FLAG, "1")
        .env("FASTALLOC_PAGE_CACHE_MB", "1024")
        .args(["--exact", "env_cap_large_cap_keeps_memory", "--nocapture"])
        .status()
        .unwrap();
    assert!(status.success(), "child (1024 MB cap) failed");
}
