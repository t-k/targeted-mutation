mod common;

use std::fs;
use std::path::{Path, PathBuf};

fn temp_crate(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tmt-initial-eta-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"eta-demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("src/lib.rs"),
        "// line 1: comment only\n\
         pub fn add_positive(a: i32, b: i32) -> i32 {\n\
             if a > 10 { a + b } else { b }\n\
         }\n\
         #[cfg(test)]\n\
         mod tests {\n\
             use super::*;\n\
             #[test]\n\
             fn checks_add_positive() {\n\
                 assert_eq!(add_positive(11, 3), 14);\n\
                 assert_eq!(add_positive(10, 3), 3);\n\
                 assert_eq!(add_positive(9, 3), 3);\n\
             }\n\
         }\n",
    )
    .unwrap();
    dir
}

fn run_tmt(dir: &Path, args: &[&str]) -> (i32, String, String) {
    let output = common::fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg("tmt")
        .arg(dir)
        .args(args)
        .output()
        .expect("run cargo-tmt");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn find_estimate_line<'a>(stderr: &'a str, label: &str) -> Option<&'a str> {
    stderr
        .lines()
        .find(|line| line.starts_with("tmt: evaluating ") && line.contains(label))
}

#[test]
fn e2e_initial_eta_emits_for_probe_and_source_only_and_respects_quiet() {
    let dir = temp_crate("main");

    // 1. Default probe mode emits initial ETA with jobs=1, baseline build/test, and est.
    let (code, _, stderr) = run_tmt(&dir, &[]);
    assert_eq!(code, 0, "stderr:\n{stderr}");
    let line = find_estimate_line(&stderr, "mutant(s)")
        .unwrap_or_else(|| panic!("expected initial ETA line in stderr:\n{stderr}"));
    assert!(line.contains("(jobs=1, baseline build="), "line: {line}");
    assert!(line.contains(", test="), "line: {line}");
    assert!(line.contains(", est. ~"), "line: {line}");
    assert!(line.ends_with(")..."), "line: {line}");

    // Parse mutant count from `tmt: evaluating N mutant(s) ...` to verify `-j` clamping.
    let total: usize = line
        .strip_prefix("tmt: evaluating ")
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("failed to parse mutant count from: {line}"));
    assert!(total >= 1, "expected at least 1 mutant, got {total}");

    // 2. `-j` larger than total mutants clamps effective `jobs=` to `total`.
    let oversized_jobs = (total + 5).to_string();
    let (code, _, stderr) = run_tmt(&dir, &["-j", &oversized_jobs]);
    assert_eq!(code, 0, "stderr:\n{stderr}");
    let line = find_estimate_line(&stderr, "mutant(s)")
        .unwrap_or_else(|| panic!("expected initial ETA line in stderr:\n{stderr}"));
    assert!(
        line.contains(&format!("(jobs={total}, baseline build=")),
        "expected jobs clamped to {total}, got: {line}"
    );

    // 3. `--quiet` suppresses the initial ETA line.
    let (code, _, stderr) = run_tmt(&dir, &["--quiet"]);
    assert_eq!(code, 0, "stderr:\n{stderr}");
    assert!(
        !stderr.contains("tmt: evaluating "),
        "expected no initial ETA under --quiet, stderr:\n{stderr}"
    );

    // 4. `--source-only` emits source mutant initial ETA with jobs=1.
    let (code, _, stderr) = run_tmt(&dir, &["--source-only"]);
    assert_eq!(code, 0, "stderr:\n{stderr}");
    let line = find_estimate_line(&stderr, "source mutant(s)")
        .unwrap_or_else(|| panic!("expected source mutant initial ETA line in stderr:\n{stderr}"));
    assert!(line.contains("(jobs=1, baseline build="), "line: {line}");
    assert!(line.contains(", test="), "line: {line}");
    assert!(line.contains(", est. ~"), "line: {line}");

    // 5. Zero mutation sites (comment-only line) emits no initial ETA line.
    let (code, _, stderr) = run_tmt(&dir, &["--lines", "src/lib.rs:1"]);
    assert_eq!(code, 0, "stderr:\n{stderr}");
    assert!(
        !stderr.contains("tmt: evaluating "),
        "expected no initial ETA for zero mutants, stderr:\n{stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}
