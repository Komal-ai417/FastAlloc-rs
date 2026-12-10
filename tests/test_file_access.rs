//! Runner for the file-access probe (port of the ctest registration of the
//! C++ `fast_alloc_file_access_tests`): each case runs in a fresh child
//! process of `src/bin/file_access_probe.rs`, which is linked with
//! `--wrap=fopen,--wrap=open,--wrap=openat` (see `build.rs`) so every file
//! the library opens is counted.
//!
//! Linux only, like the C++ target: on other platforms this test target
//! compiles to nothing.

#[cfg(target_os = "linux")]
#[test]
fn the_allocator_opens_no_file_and_ignores_the_cpu_paging_capability() {
    let bin = env!("CARGO_BIN_EXE_file_access_probe");
    let out = std::process::Command::new(bin)
        .output()
        .expect("running the file-access probe");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    print!("{stdout}");
    assert!(
        out.status.success(),
        "a file-access case failed; see the case statuses above"
    );
    assert!(stdout.contains("FILE-CALLS"), "the io case did not report");
    assert!(
        stdout.contains("PAGING-CAPABILITY"),
        "the paging case did not report"
    );
    assert!(stdout.contains("FILE-ACCESS-OK"));
    // The children themselves must have seen zero file calls.
    assert!(stdout.contains("FILE-CALLS fopen=0 open=0 openat=0"));
    assert!(stdout.contains("file-calls=0"));
}
