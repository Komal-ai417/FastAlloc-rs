//! Port of `fuzz/fuzz_ops_libfuzzer.cpp` — the cargo-fuzz entry point.
//!
//! Run with cargo-fuzz (https://github.com/rust-fuzz/cargo-fuzz):
//!   cargo +nightly fuzz run fuzz_ops -- -max_total_time=60
//!
//! Without cargo-fuzz, use the standalone driver instead:
//!   cargo run --release --bin fuzz_standalone -- --seconds 60

#![no_main]

use libfuzzer_sys::fuzz_target;

#[path = "../../fuzz/fuzz_core.rs"]
mod fuzz_core;

fuzz_target!(|data: &[u8]| {
    fuzz_core::run(data);
    fuzz_core::reset_state();
});
