//! Build script of the FastAlloc-rs package.
//!
//! Its only job today is the link wrapping of the file-access probe: the
//! port of `tests/test_file_access.cpp` links with
//! `--wrap=fopen,--wrap=open,--wrap=openat` so it can count the files the
//! library opens (and answer a request for /proc/cpuinfo with a text of
//! its choosing). That needs a GNU- or lld-style linker, so the flag is
//! emitted on Linux only, exactly where the C++ CMake target exists.
use std::env;

fn main() {
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "linux" {
        println!(
            "cargo:rustc-link-arg-bin=file_access_probe=\
             -Wl,--wrap=fopen,--wrap=open,--wrap=openat"
        );
    }
}
