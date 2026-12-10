//! Port of `fuzz/fuzz_standalone.cpp` — the standalone fuzz driver: feeds
//! the op interpreter pseudo-random streams for a bounded number of
//! iterations (or seconds), then reports.
//!
//! USAGE: fuzz_standalone [--iters N] [--seconds S] [--seed S]

use std::time::{Duration, Instant};

#[path = "../../fuzz/fuzz_core.rs"]
mod fuzz_core;

fn main() {
    let mut iters: u64 = 200_000;
    let mut seconds: u64 = 60;
    let mut seed: u64 = 0x9E3779B97F4A7C15;
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        let a = args[i].as_str();
        let mut next = || -> Option<String> {
            i += 1;
            args.get(i).cloned()
        };
        match a {
            "--iters" => {
                if let Some(v) = next() {
                    iters = v.parse().unwrap_or(iters);
                }
            }
            "--seconds" => {
                if let Some(v) = next() {
                    seconds = v.parse().unwrap_or(seconds);
                }
            }
            "--seed" => {
                if let Some(v) = next() {
                    seed = v.parse().unwrap_or(seed);
                }
            }
            _ => {}
        }
        i += 1;
    }

    // Seed from the clock when not pinned.
    if seed == 0x9E3779B97F4A7C15 {
        seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1)
            | 1;
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }
    let mut rng = Rng(seed);
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut total_ops = 0u64;
    let mut rounds = 0u64;

    // The stream buffer of the C++ driver (kMaxStream bytes).
    const STREAM: usize = 4096;
    let mut buf = vec![0u8; STREAM];

    for _ in 0..iters {
        if Instant::now() >= deadline {
            break;
        }
        for b in buf.iter_mut() {
            *b = rng.next() as u8;
        }
        total_ops += fuzz_core::run(&buf) as u64;
        rounds += 1;
        if rounds % 4096 == 0 {
            fuzz_core::reset_state();
        }
    }
    fuzz_core::reset_state();
    println!(
        "fuzz_standalone: {} rounds, {} ops, seed {:#x} - OK",
        rounds, total_ops, seed
    );
}
