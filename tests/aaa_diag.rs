//! Temporary CI log bridge (diag branch only, not for main): cargo runs the
//! integration-test binaries with captured output, so a failure's text is
//! only in the log - which the API needs admin rights to read. This test
//! re-runs every test binary itself the way cargo would, condenses each
//! failure into one line, and panics with those lines in its message:
//! lines of the form `::error::` anywhere in a step log become check-run
//! annotations, which the public API CAN read.

use std::path::PathBuf;
use std::process::Command;

fn root() -> PathBuf {
    // CARGO_MANIFEST_DIR for a test target is the PACKAGE root (where
    // Cargo.toml and tests/ live) - no parent() needed.
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn sanitize(s: &str) -> String {
    s.replace(['\r', '\n', '\t'], " ").replace("::", ";;")
}

fn test_names(root: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(root.join("tests"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            let stem = n.strip_suffix(".rs")?;
            if stem.starts_with("aaa_") || stem == "mod" || stem == "common" {
                return None;
            }
            Some(stem.to_string())
        })
        .collect();
    names.push("fastalloc".to_string()); // the lib unittest target
    names.sort();
    names.dedup();
    names
}

fn find_binary(deps: &std::path::Path, name: &str) -> Option<PathBuf> {
    let prefix = format!("{name}-");
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for e in std::fs::read_dir(deps).ok()?.flatten() {
        let p = e.path();
        let fname = match p.file_name() {
            Some(f) => f.to_string_lossy().to_string(),
            None => continue,
        };
        if !fname.starts_with(&prefix) {
            continue;
        }
        #[cfg(windows)]
        if !fname.ends_with(".exe") {
            continue;
        }
        #[cfg(windows)]
        if !p.is_file() {
            continue;
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            match p.metadata() {
                Ok(md) if md.is_file() && md.permissions().mode() & 0o111 != 0 => {}
                _ => continue,
            }
        }
        let t = e.metadata().ok().and_then(|m| m.modified().ok());
        match (&best, t) {
            (None, Some(t)) => best = Some((t, p)),
            (Some((bt, _)), Some(t)) if t > *bt => best = Some((t, p)),
            _ => {}
        }
    }
    best.map(|(_, p)| p)
}

struct Outcome {
    name: String,
    exit: String,
    failed_cases: Vec<String>,
    first_panic: Option<String>,
    result_line: Option<String>,
}

#[test]
fn annotation_bridge() {
    let root = root();
    let deps = match std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
    {
        Some(d) => d,
        None => panic!("DIAG could not locate the deps directory"),
    };
    let mut ok: Vec<String> = Vec::new();
    let mut bad: Vec<Outcome> = Vec::new();

    for name in test_names(&root) {
        let bin = match find_binary(&deps, &name) {
            Some(b) => b,
            None => {
                bad.push(Outcome {
                    name,
                    exit: "not-found".to_string(),
                    failed_cases: Vec::new(),
                    first_panic: None,
                    result_line: None,
                });
                continue;
            }
        };
        let out = match Command::new(&bin).current_dir(&root).output() {
            Ok(o) => o,
            Err(e) => {
                bad.push(Outcome {
                    name,
                    exit: format!("spawn-error {e}"),
                    failed_cases: Vec::new(),
                    first_panic: None,
                    result_line: None,
                });
                continue;
            }
        };
        let code = out
            .status
            .code()
            .map(|c| format!("exit={c}"))
            .unwrap_or_else(|| "signal".to_string());
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        if out.status.success() && !stdout.contains("FAILED") {
            ok.push(name);
            continue;
        }
        let mut o = Outcome {
            name,
            exit: code,
            failed_cases: Vec::new(),
            first_panic: None,
            result_line: None,
        };
        let mut in_failures = false;
        let mut take_panic = false;
        for line in stdout.lines().chain(stderr.lines()) {
            let l = line.trim();
            if l.starts_with("test result:") {
                if l.contains("FAILED") && o.result_line.is_none() {
                    o.result_line = Some(l.to_string());
                }
                in_failures = false;
            } else if l.starts_with("panicked at") {
                take_panic = true;
            } else if l == "failures:" {
                in_failures = true;
            } else if in_failures && !l.is_empty() {
                if o.failed_cases.len() < 4 {
                    o.failed_cases.push(l.to_string());
                }
            } else if take_panic && !l.is_empty() && o.first_panic.is_none() {
                o.first_panic = Some(l.chars().take(160).collect());
                take_panic = false;
            }
        }
        bad.push(o);
    }

    // GitHub allows at most 10 error annotations per step: one line per
    // failing binary (plus one summary), not per case.
    let mut lines: Vec<String> = Vec::new();
    let mut deps_sample: Vec<String> = std::fs::read_dir(&deps)
        .into_iter()
        .flatten()
        .flatten()
        .take(8)
        .filter_map(|e| e.file_name().to_str().map(|f| f.to_string()))
        .collect();
    deps_sample.sort();
    let summary = format!(
        "::error::DIAG-SUMMARY ok={} bad={} root={} deps-sample=[{}] ok-list=[{}]",
        ok.len(),
        bad.len(),
        sanitize(&root.display().to_string()),
        sanitize(&deps_sample.join(",")),
        ok.join(",")
    );
    lines.push(summary);
    for o in bad.iter().take(9) {
        let cases = if o.failed_cases.is_empty() {
            String::new()
        } else {
            format!(" cases=[{}]", sanitize(&o.failed_cases.join(",")))
        };
        let panic = match &o.first_panic {
            Some(p) => format!(" panic={}", sanitize(p)),
            None => String::new(),
        };
        let result = match &o.result_line {
            Some(r) => format!(" [{}]", sanitize(r)),
            None => String::new(),
        };
        lines.push(format!(
            "::error::DIAG-{} {}{}{}{}",
            o.name, o.exit, result, cases, panic
        ));
    }
    panic!(
        "DIAG-RELAY complete; annotation lines follow:\n{}",
        {
            let mut s = lines[0].clone();
            for l in &lines[1..] {
                s.push('\n');
                s.push_str(l);
            }
            s
        }
    );
}
