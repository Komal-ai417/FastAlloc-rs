//! Port of `tests/test_override_new.cpp` — the Rust equivalent of routing
//! every standard C++ `new`/`delete` through FastAlloc: this test binary
//! installs FastAlloc as its `#[global_allocator]` and exercises the whole
//! standard library on top of it.

#[global_allocator]
static ALLOC: fastalloc::FastAlloc = fastalloc::FastAlloc;

#[test]
fn boxed_values() {
    let b = Box::new(0xDEADBEEFu64);
    assert_eq!(*b, 0xDEADBEEF);
    drop(b);

    let mut v: Box<[u8]> = vec![7u8; 1 << 20].into_boxed_slice(); // 1 MB
    assert_eq!(v.len(), 1 << 20);
    for x in v.iter_mut() {
        *x = 0x5A;
    }
    assert!(v.iter().all(|&x| x == 0x5A));
}

#[test]
fn vec_growth_and_data_integrity() {
    let mut v = Vec::with_capacity(16);
    for i in 0..100_000u64 {
        v.push(i);
    }
    for (i, x) in v.iter().enumerate() {
        assert_eq!(*x, i as u64);
    }
    v.truncate(50_000);
    v.shrink_to_fit();
    assert_eq!(v.len(), 50_000);
}

#[test]
fn string_formatting() {
    let mut s = String::with_capacity(64);
    for i in 0..10_000 {
        s.push_str(&format!("line-{}\n", i));
    }
    assert!(s.contains("line-9999\n"));
    assert_eq!(s.lines().count(), 10_000);
}

#[test]
fn hashmap_and_collections() {
    use std::collections::{BTreeMap, HashMap, VecDeque};
    let mut m: HashMap<u64, Vec<u8>> = HashMap::new();
    for i in 0..1000u64 {
        m.insert(i, vec![(i & 0xFF) as u8; (i % 300) as usize]);
    }
    for (k, v) in &m {
        assert_eq!(v.len(), (*k % 300) as usize);
        assert!(v.iter().all(|&x| x == (*k & 0xFF) as u8));
    }
    let mut bt: BTreeMap<u64, u64> = BTreeMap::new();
    for i in 0..1000u64 {
        bt.insert(i, i.wrapping_mul(0x9E3779B97F4A7C15));
    }
    assert_eq!(bt.len(), 1000);
    let mut dq: VecDeque<u64> = VecDeque::new();
    for i in 0..10_000 {
        dq.push_back(i);
        if i % 3 == 0 {
            dq.pop_front();
        }
    }
    assert!(!dq.is_empty());
}

#[test]
fn over_aligned_types() {
    // C++17 alignas / align_val_t equivalent: a 256-byte aligned type goes
    // through fast_aligned_alloc under the GlobalAlloc impl.
    #[repr(align(256))]
    #[derive(Clone, Copy)]
    #[allow(dead_code)] // the array exists to widen the type to 512 bytes
    struct Big([u64; 64]);
    let b = Box::new(Big([0; 64]));
    assert_eq!((&*b as *const Big as usize) % 256, 0);
    let v: Vec<Big> = vec![Big([0; 64]); 32];
    assert_eq!(v.capacity(), 32);
    for x in &v {
        assert_eq!((x as *const Big as usize) % 256, 0);
    }
    // Alignment above the allocator's 4096 maximum: Layout never produces it
    // through normal Rust types, but exercise the boundary directly.
    #[repr(align(4096))]
    #[derive(Default)]
    #[allow(dead_code)] // the array exists to widen the type past the stash
    struct Huge([u8; 8]);
    let h = Box::new(Huge::default());
    assert_eq!((&*h as *const Huge as usize) % 4096, 0);
}

#[test]
fn channels_and_threads() {
    use std::sync::mpsc;
    use std::sync::Arc;
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let arc = Arc::new([0x11u8; 128]);
    let mut handles = Vec::new();
    for t in 0..4usize {
        let tx = tx.clone();
        let arc = Arc::clone(&arc);
        handles.push(std::thread::spawn(move || {
            for i in 0..2000usize {
                let mut v = Vec::with_capacity(i % 512);
                v.extend_from_slice(&arc[..]);
                v.push(i as u8);
                let _ = tx.send(v);
            }
            t
        }));
    }
    drop(tx);
    let mut count = 0;
    for v in rx {
        assert_eq!(v.len(), 129);
        assert!(v[..128].iter().all(|&x| x == 0x11));
        count += 1;
    }
    assert_eq!(count, 4 * 2000);
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(Arc::strong_count(&arc), 1);
}

#[test]
fn zero_sized_and_odd_sizes() {
    // ZSTs and tiny allocations through the standard machinery.
    let v: Vec<()> = vec![(); 1000];
    assert_eq!(v.len(), 1000);
    drop(v);
    let s = "hello".to_string();
    assert_eq!(s, "hello");
    let small: Vec<u8> = Vec::with_capacity(1);
    assert_eq!(small.capacity(), 1);
}

#[test]
fn leak_and_reclaim() {
    // Box::leak + manual Drop (the C++ suite's placement-new analogue).
    let leaked: &'static mut [u64] = Box::leak(vec![0xABu64; 4096].into_boxed_slice());
    assert!(leaked.iter().all(|&x| x == 0xAB));
    unsafe {
        drop(Box::from_raw(leaked as *mut [u64]));
    }
    // And an ordinary box after the reclaim.
    let b = Box::new(42u64);
    assert_eq!(*b, 42);
}

#[test]
fn large_allocations_via_std() {
    // Multi-megabyte Vecs ride the large-span path.
    let mut big = vec![0u8; 8 * 1024 * 1024];
    assert_eq!(big.len(), 8 * 1024 * 1024);
    big[0] = 1;
    big[8 * 1024 * 1024 - 1] = 2;
    assert_eq!(big[0], 1);
    assert_eq!(big[8 * 1024 * 1024 - 1], 2);
    // realloc through Vec growth
    big.extend_from_slice(&[3u8; 1024]);
    assert_eq!(big.len(), 8 * 1024 * 1024 + 1024);
}

#[test]
fn stdlib_smoke_after_everything() {
    // After all the churn above, the process stays healthy.
    let now = std::time::SystemTime::now();
    let _ = format!("{now:?}");
    let path = std::env::temp_dir();
    let _ = path.to_string_lossy();
    let lock = std::sync::Mutex::new(0u64);
    let mut g = lock.lock().unwrap();
    *g += 1;
    assert_eq!(*g, 1);
}
