mod common;

use common::OutputWithinLimit;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_cargo-tmt")
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(name)
}

fn scratch(label: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("tmt-v024-{label}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn json_out_writes_json_with_gate_alongside_markdown_summary() {
    let dir = scratch("json-out");
    let work = dir.join("work");
    let json_path = dir.join("tmt-report.json");
    let out = Command::new(bin())
        .arg(fixture("eligibility"))
        .args(["--markdown-summary", "--quiet", "--work-dir"])
        .arg(&work)
        .arg("--json-out")
        .arg(&json_path)
        .output_within_limit()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("eligibility"), "stdout: {stdout}");
    let json_text = fs::read_to_string(&json_path).unwrap();
    let report: serde_json::Value = serde_json::from_str(&json_text).unwrap();
    assert_eq!(report["package"], "eligibility");
    assert_eq!(report["gate"]["exit_code"], 2);
    assert_eq!(report["gate"]["reason"], "gaps_found");
    assert_eq!(report["gate"]["ignore_likely_equivalent"], false);
    assert_eq!(report["gate"]["actionable_findings"], 1);
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn broken_pipe_exits_one_without_panicking_for_all_formats() {
    for format in ["text", "json", "markdown", "markdown-summary"] {
        let mut child = Command::new(bin())
            .arg(fixture("eligibility"))
            .args(["--list", "--format", format, "--quiet"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Close the read end immediately to trigger BrokenPipe on stdout writes.
        drop(child.stdout.take());
        let output = common::wait_within_limit(child).unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_ne!(
            output.status.code(),
            Some(101),
            "format `{format}` panicked on broken pipe: {stderr}"
        );
        // Depending on OS pipe buffer size vs output size, small outputs may still succeed (0),
        // or fail cleanly with exit code 1 (never 101 panic).
        assert!(
            matches!(output.status.code(), Some(0 | 1)),
            "format `{format}` unexpected exit {:?}: {stderr}",
            output.status.code()
        );
    }
}

#[test]
fn since_diff_ignores_gitattributes_minus_diff_on_rust_sources() {
    let dir = scratch("gitattributes");
    let repo = dir.join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"attrdemo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(repo.join(".gitattributes"), "src/lib.rs -diff\n").unwrap();
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn senior(age: u32) -> bool {\n    age >= 65\n}\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn extremes() {\n        assert!(!senior(10));\n        assert!(senior(90));\n    }\n}\n",
    )
    .unwrap();
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "test@example.com"],
        &["config", "user.name", "Test"],
        &["add", "."],
        &["commit", "-q", "--no-gpg-sign", "-m", "init"],
    ] {
        let out = common::git_command(&repo)
            .args(args)
            .output_within_limit()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed: {out:?}");
    }
    // Change threshold 65 -> 66 in a file marked `-diff` in `.gitattributes`.
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn senior(age: u32) -> bool {\n    age >= 66\n}\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn extremes() {\n        assert!(!senior(10));\n        assert!(senior(90));\n    }\n}\n",
    )
    .unwrap();

    let work = dir.join("work");
    let out = Command::new(bin())
        .arg(&repo)
        .args(["--since", "HEAD", "--json", "--quiet", "--work-dir"])
        .arg(&work)
        .output_within_limit()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "expected gap to be detected despite `-diff`, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!report["findings"].as_array().unwrap().is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn constant_result_zero_arg_functions_have_no_false_input_gaps() {
    let dir = scratch("const-fn");
    let pkg = dir.join("pkg");
    fs::create_dir_all(pkg.join("src")).unwrap();
    fs::write(
        pkg.join("Cargo.toml"),
        "[package]\nname = \"constdemo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        pkg.join("src/lib.rs"),
        "pub fn yes() -> bool { true }\npub fn no() -> bool { false }\npub fn empty() -> Option<u32> { None }\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn all() {\n        assert!(yes());\n        assert!(!no());\n        assert_eq!(empty(), None);\n    }\n}\n",
    )
    .unwrap();
    let work = dir.join("work");
    let out = Command::new(bin())
        .arg(&pkg)
        .args(["--json", "--quiet", "--work-dir"])
        .arg(&work)
        .output_within_limit()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected 0 gaps for fully tested constant functions, stdout: {}, stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = fs::remove_dir_all(&dir);
}
