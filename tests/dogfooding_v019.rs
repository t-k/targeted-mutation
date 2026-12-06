//! Integration and PICT-driven tests for v0.19.0 dogfooding fixes:
//! - ISSUE-001: `wrapper_grace_outcomes` always emitted (including zeros) when `--test-wrapper` is configured
//! - ISSUE-002: Completed baseline timings and concise baseline log summaries on baseline failure/timeout
//! - ISSUE-003: Structured JSON output (`evaluation: "baseline_failed"`) on baseline failure/timeout

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{OutputWithinLimit, fixture_command};
use serde_json::Value;
use targeted_mutation::driver::{self, BaselineError};
use targeted_mutation::report::{
    self, BaselineFailureDiagnostic, BaselineTimeoutDiagnostic, BaselineTimingEntry, Evaluation,
    Report, WrapperGraceOutcomes,
};

fn tmt(dir: &Path, args: &[&str]) -> (i32, String, String) {
    let output = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg(dir)
        .args(args)
        .output_within_limit()
        .unwrap();
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("dogfood-v019-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_crate(dir: &Path, name: &str, lib_rs: &str) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n"
        ),
    )
    .unwrap();
    fs::write(dir.join("src/lib.rs"), lib_rs).unwrap();
}

#[test]
fn pict_dogfooding_v019_matrix() {
    let table = include_str!("data/dogfooding_v019.pict.tsv");
    let mut rows = 0usize;
    for (idx, line) in table.lines().enumerate().skip(1) {
        if line.trim().is_empty() {
            continue;
        }
        rows += 1;
        let cols: Vec<&str> = line.split('\t').collect();
        assert_eq!(cols.len(), 5, "row {idx}: {line}");
        let (format, outcome, completed_kind, log_kind, grace_kind) =
            (cols[0], cols[1], cols[2], cols[3], cols[4]);

        let raw_log = match log_kind {
            "libtest_panic" => {
                "running 2 tests\ntest ok_one ... ok\nthread 'broken' panicked at src/lib.rs:10:5:\nassertion failed: expected 1\nnote: run with `RUST_BACKTRACE=1`\ntest broken ... FAILED\n\ntest result: FAILED. 1 passed; 1 failed;\n"
            }
            "generic_lines" => "booting service\nstep 1\nstep 2\nhung before exit\n",
            "empty" => "",
            other => panic!("unexpected LogKind: {other}"),
        };
        let summary = driver::summarize_baseline_log(raw_log);
        match log_kind {
            "libtest_panic" => {
                assert!(summary.iter().any(|l| l.contains("panicked at")));
                assert!(summary.iter().any(|l| l.contains("assertion failed")));
                assert!(summary.iter().any(|l| l.contains("test broken ... FAILED")));
                assert!(!summary.iter().any(|l| l.contains("RUST_BACKTRACE")));
            }
            "generic_lines" => {
                assert_eq!(summary.len(), 4);
                assert_eq!(summary.last().unwrap(), "hung before exit");
            }
            "empty" => assert!(summary.is_empty()),
            _ => unreachable!(),
        }

        let completed_timings = if completed_kind == "some" {
            vec![BaselineTimingEntry {
                runner: "demo::unit_fast".into(),
                test: Some("unit_fast".into()),
                elapsed_seconds: 0.042,
            }]
        } else {
            vec![]
        };

        if outcome == "pass" {
            let mut rep = Report {
                package: "demo".into(),
                ..Report::default()
            };
            rep.wrapper_grace_outcomes = match grace_kind {
                "disabled" => None,
                "zero_grace" => Some(WrapperGraceOutcomes {
                    exited: 0,
                    expired: 0,
                }),
                "grace_exited" => Some(WrapperGraceOutcomes {
                    exited: 1,
                    expired: 0,
                }),
                "grace_expired" => Some(WrapperGraceOutcomes {
                    exited: 0,
                    expired: 1,
                }),
                other => panic!("unexpected WrapperGrace: {other}"),
            };
            let json = serde_json::to_value(&rep).unwrap();
            match grace_kind {
                "disabled" => assert!(json.get("wrapper_grace_outcomes").is_none()),
                "zero_grace" => {
                    assert_eq!(json["wrapper_grace_outcomes"]["exited"], 0);
                    assert_eq!(json["wrapper_grace_outcomes"]["expired"], 0);
                }
                "grace_exited" => {
                    assert_eq!(json["wrapper_grace_outcomes"]["exited"], 1);
                    assert_eq!(json["wrapper_grace_outcomes"]["expired"], 0);
                }
                "grace_expired" => {
                    assert_eq!(json["wrapper_grace_outcomes"]["exited"], 0);
                    assert_eq!(json["wrapper_grace_outcomes"]["expired"], 1);
                }
                _ => unreachable!(),
            }
        } else {
            let err = match outcome {
                "timeout" => BaselineError::Timeout {
                    diagnostic: Box::new(BaselineTimeoutDiagnostic {
                        schema_version: report::SCHEMA_VERSION,
                        package: "demo".into(),
                        stage: "baseline_trace",
                        runner: "demo::slow".into(),
                        test: Some("slow".into()),
                        elapsed_seconds: 1.05,
                        budget_seconds: 1,
                        completed_baselines: completed_timings.len(),
                        total_baselines: completed_timings.len() + 1,
                        partial_baseline: true,
                        log: PathBuf::from("baseline-0.log"),
                        lines: vec![],
                        rerun_args: vec!["--include-test".into(), "slow".into()],
                        exclude_args: vec!["--exclude-test".into(), "slow".into()],
                        completed_timings: completed_timings.clone(),
                        log_summary: summary.clone(),
                    }),
                    wrapper_grace_outcomes: None,
                    message: "baseline timeout".into(),
                },
                "fail" | "unable" => BaselineError::Failed {
                    diagnostic: Box::new(BaselineFailureDiagnostic {
                        schema_version: report::SCHEMA_VERSION,
                        package: "demo".into(),
                        stage: "baseline_trace",
                        runner: "demo::broken".into(),
                        test: Some("broken".into()),
                        reason: if outcome == "fail" {
                            "do not pass on the unmutated code"
                        } else {
                            "could not be evaluated on the unmutated code"
                        },
                        elapsed_seconds: 0.15,
                        completed_baselines: completed_timings.len(),
                        total_baselines: completed_timings.len() + 1,
                        log: PathBuf::from("baseline-0.log"),
                        completed_timings: completed_timings.clone(),
                        log_summary: summary.clone(),
                    }),
                    wrapper_grace_outcomes: None,
                    message: "baseline failed".into(),
                },
                other => panic!("unexpected BaselineOutcome: {other}"),
            };
            let rep = err.to_report();
            assert_eq!(rep.evaluation, Evaluation::BaselineFailed);
            let json = serde_json::to_value(&rep).unwrap();
            assert_eq!(json["schema_version"], report::SCHEMA_VERSION);
            assert_eq!(json["evaluation"], "baseline_failed");
            assert_eq!(json["package"], "demo");
            assert!(!format.is_empty() && !json["error"].as_str().unwrap().is_empty());
            if outcome == "timeout" {
                assert!(json.get("baseline_timeout").is_some());
                assert!(json.get("baseline_failure").is_none());
            } else {
                assert!(json.get("baseline_failure").is_some());
                assert!(json.get("baseline_timeout").is_none());
            }
        }
    }
    assert!(
        rows >= 26,
        "expected at least 26 PICT rows to execute, got {rows}"
    );
}

#[test]
fn summarize_baseline_log_caps_line_count_and_bytes() {
    let mut big = String::new();
    for i in 0..100 {
        big.push_str(&format!("test suite::case_{i} ... FAILED\n"));
    }
    let summary = driver::summarize_baseline_log(&big);
    assert!(summary.len() <= 20, "summary should cap at 20 lines");
    let total_bytes: usize = summary.iter().map(|l| l.len() + 1).sum();
    assert!(total_bytes <= 2048, "summary should cap at 2048 bytes");

    // A single huge multibyte UTF-8 line must be truncated on a char boundary and never
    // starve subsequent failure lines.
    let huge_utf8 = format!("error: {}\ntest broken ... FAILED\n", "あ".repeat(700));
    let utf8_summary = driver::summarize_baseline_log(&huge_utf8);
    assert_eq!(utf8_summary.len(), 2, "got: {utf8_summary:?}");
    assert!(utf8_summary[0].ends_with("..."));
    assert!(utf8_summary[0].len() <= 256);
    assert_eq!(utf8_summary[1], "test broken ... FAILED");
}

#[cfg(unix)]
#[test]
fn baseline_error_report_serializes_non_utf8_log_path_and_wrapper_grace_outcomes() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let non_utf8 = PathBuf::from(OsString::from_vec(b"/tmp/baseline-\xff.log".to_vec()));
    let err = BaselineError::Timeout {
        diagnostic: Box::new(BaselineTimeoutDiagnostic {
            schema_version: report::SCHEMA_VERSION,
            package: "demo".into(),
            stage: "baseline_trace",
            runner: "demo::slow".into(),
            test: Some("slow".into()),
            elapsed_seconds: 1.0,
            budget_seconds: 1,
            completed_baselines: 0,
            total_baselines: 1,
            partial_baseline: true,
            log: non_utf8,
            lines: vec![],
            rerun_args: vec![],
            exclude_args: vec![],
            completed_timings: vec![],
            log_summary: vec![],
        }),
        wrapper_grace_outcomes: Some(WrapperGraceOutcomes {
            exited: 1,
            expired: 0,
        }),
        message: "baseline timeout".into(),
    };
    let json: Value = serde_json::to_value(err.to_report()).expect("lossy path serializes");
    assert_eq!(json["evaluation"], "baseline_failed");
    assert_eq!(json["wrapper_grace_outcomes"]["exited"], 1);
    assert_eq!(json["wrapper_grace_outcomes"]["expired"], 0);
    assert!(
        json["baseline_timeout"]["log"]
            .as_str()
            .unwrap()
            .contains("baseline-")
    );
}

#[test]
fn baseline_failure_emits_structured_json_and_concise_summary() {
    let dir = temp_dir("baseline-fail");
    let work = dir.join("work");
    let lib_rs = r#"
pub fn add(a: i32, b: i32) -> i32 {
    a + b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fast_pass() {
        assert_eq!(add(1, 2), 3);
    }

    #[test]
    fn z_broken_fail() {
        for i in 0..300 {
            println!("noisy debug line {i}: {}", "x".repeat(80));
        }
        assert_eq!(add(1, 2), 999, "intentional baseline failure");
    }
}
"#;
    write_crate(&dir, "baseline-fail-demo", lib_rs);

    let (code, stdout, stderr) = tmt(
        &dir,
        &[
            "--work-dir",
            work.to_str().unwrap(),
            "--isolate-tests",
            "--format",
            "json",
        ],
    );
    assert_eq!(code, 1, "stderr:\n{stderr}");
    assert!(
        !stdout.trim().is_empty(),
        "expected structured JSON on stdout instead of 0 bytes"
    );
    let json: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("stdout must be valid JSON: {e}\nstdout:\n{stdout}");
    });
    assert_eq!(json["schema_version"], report::SCHEMA_VERSION);
    assert_eq!(json["package"], "baseline-fail-demo");
    assert_eq!(json["evaluation"], "baseline_failed");
    assert!(json["baseline_failure"].is_object());
    assert_eq!(
        json["baseline_failure"]["reason"],
        "do not pass on the unmutated code"
    );
    assert_eq!(json["baseline_failure"]["completed_baselines"], 1);
    assert_eq!(json["baseline_failure"]["total_baselines"], 2);
    let timings = json["baseline_failure"]["completed_timings"]
        .as_array()
        .expect("completed_timings array");
    assert_eq!(timings.len(), 1);
    assert!(
        timings[0]["runner"]
            .as_str()
            .unwrap()
            .contains("a_fast_pass")
    );
    let summary = json["baseline_failure"]["log_summary"]
        .as_array()
        .expect("log_summary array");
    assert!(
        summary
            .iter()
            .any(|l| l.as_str().unwrap().contains("z_broken_fail"))
    );
    assert!(
        !summary
            .iter()
            .any(|l| l.as_str().unwrap().contains("noisy debug line 10:")),
        "noisy stdout lines should not flood concise summary: {summary:?}"
    );
    assert!(stderr.contains("do not pass on the unmutated code"));
    assert!(stderr.contains("baseline timings (1/2 completed):"));
    assert!(stderr.contains("log summary:"));
    assert!(stderr.contains("full output:"));
    // Concise stderr should not dump the 24KB of noisy debug lines.
    assert!(
        stderr.len() < 4096,
        "stderr should stay concise, got {} bytes",
        stderr.len()
    );

    // `--format jsonl` also emits a structured JSON record with `evaluation: "baseline_failed"`.
    let (code_jl, stdout_jl, _) = tmt(
        &dir,
        &[
            "--work-dir",
            work.to_str().unwrap(),
            "--isolate-tests",
            "--format",
            "jsonl",
        ],
    );
    assert_eq!(code_jl, 1);
    let jl: Value = serde_json::from_str(stdout_jl.trim()).unwrap();
    assert_eq!(jl["evaluation"], "baseline_failed");
    assert!(jl["baseline_failure"].is_object());

    // `--format text` keeps stdout empty and reports concisely on stderr.
    let (code_txt, stdout_txt, stderr_txt) = tmt(
        &dir,
        &[
            "--work-dir",
            work.to_str().unwrap(),
            "--isolate-tests",
            "--format",
            "text",
        ],
    );
    assert_eq!(code_txt, 1);
    assert!(stdout_txt.is_empty());
    assert!(stderr_txt.contains("baseline timings (1/2 completed):"));
}

#[test]
fn baseline_timeout_emits_structured_json_and_completed_timings() {
    let dir = temp_dir("baseline-timeout-json");
    let work = dir.join("work");
    let lib_rs = r#"
pub fn inc(x: i32) -> i32 {
    x + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fast_ok() {
        assert_eq!(inc(1), 2);
    }

    #[test]
    fn z_slow_hang() {
        std::thread::sleep(std::time::Duration::from_secs(10));
        assert_eq!(inc(2), 3);
    }
}
"#;
    write_crate(&dir, "baseline-timeout-json", lib_rs);

    let (code, stdout, stderr) = tmt(
        &dir,
        &[
            "--work-dir",
            work.to_str().unwrap(),
            "--isolate-tests",
            "--baseline-timeout",
            "1",
            "--format",
            "json",
        ],
    );
    assert_eq!(code, 1, "stderr:\n{stderr}");
    let json: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("stdout must be valid JSON on baseline timeout: {e}\nstdout:\n{stdout}");
    });
    assert_eq!(json["schema_version"], report::SCHEMA_VERSION);
    assert_eq!(json["package"], "baseline-timeout-json");
    assert_eq!(json["evaluation"], "baseline_failed");
    assert_eq!(json["baseline_timeout"]["stage"], "baseline_trace");
    assert_eq!(json["baseline_timeout"]["completed_baselines"], 1);
    assert_eq!(json["baseline_timeout"]["total_baselines"], 2);
    let timings = json["baseline_timeout"]["completed_timings"]
        .as_array()
        .expect("completed_timings");
    assert_eq!(timings.len(), 1);
    assert!(timings[0]["runner"].as_str().unwrap().contains("a_fast_ok"));
    assert!(stderr.contains("baseline timings (1/2 completed):"));
    assert!(stderr.contains("(timed out)"));
}

#[cfg(unix)]
#[test]
fn wrapper_grace_outcomes_emits_zeros_and_counts_exited_and_expired() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("wrapper-grace-outcomes");
    let work = dir.join("work");
    let lib_rs = r#"
pub fn add(a: i32, b: i32) -> i32 {
    a + b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds() {
        assert_eq!(add(2, 3), 5);
        assert_eq!(add(-2, 5), 3);
    }
}
"#;
    write_crate(&dir, "wrapper-grace-demo", lib_rs);
    fs::create_dir_all(dir.join("scripts")).unwrap();

    // Wrapper that traps SIGTERM and exits cleanly immediately.
    let clean_wrapper = dir.join("scripts/wrap_clean.sh");
    fs::write(
        &clean_wrapper,
        "#!/bin/sh\ntrap 'exit 0' TERM\n\"$@\" &\npid=$!\nwait \"$pid\"\n",
    )
    .unwrap();
    fs::set_permissions(&clean_wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    // Wrapper that ignores SIGTERM so grace expires and SIGKILL is needed.
    let stubborn_wrapper = dir.join("scripts/wrap_stubborn.sh");
    fs::write(&stubborn_wrapper, "#!/bin/sh\ntrap '' TERM\n\"$@\"\n").unwrap();
    fs::set_permissions(&stubborn_wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    // 1. Without `--test-wrapper`, `wrapper_grace_outcomes` is omitted.
    let (code_no_wrap, stdout_no_wrap, stderr_no_wrap) = tmt(
        &dir,
        &[
            "--work-dir",
            work.to_str().unwrap(),
            "--isolate-tests",
            "--format",
            "json",
        ],
    );
    assert_eq!(code_no_wrap, 0, "stderr:\n{stderr_no_wrap}");
    let rep_no_wrap: Value = serde_json::from_str(&stdout_no_wrap).unwrap();
    assert!(rep_no_wrap.get("wrapper_grace_outcomes").is_none());

    // 2. With `--test-wrapper` and `--wrapper-grace 0` (no grace timeouts), both zeros are emitted!
    let (code_zero, stdout_zero, stderr_zero) = tmt(
        &dir,
        &[
            "--work-dir",
            work.to_str().unwrap(),
            "--isolate-tests",
            "--test-wrapper",
            "scripts/wrap_clean.sh",
            "--wrapper-grace",
            "0",
            "--format",
            "json",
        ],
    );
    assert_eq!(code_zero, 0, "stderr:\n{stderr_zero}");
    let rep_zero: Value = serde_json::from_str(&stdout_zero).unwrap();
    assert_eq!(rep_zero["wrapper_grace_outcomes"]["exited"], 0);
    assert_eq!(rep_zero["wrapper_grace_outcomes"]["expired"], 0);

    // 3. Crate with a mutant that triggers an infinite loop -> hits timeout and exercises grace.
    let loop_dir = temp_dir("wrapper-grace-loop");
    let loop_work = loop_dir.join("work");
    let loop_lib = r#"
pub fn step(x: i32) -> i32 {
    let mut i = 0;
    while i < x {
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_three() {
        assert_eq!(step(3), 3);
    }
}
"#;
    write_crate(&loop_dir, "wrapper-grace-loop", loop_lib);
    fs::create_dir_all(loop_dir.join("scripts")).unwrap();
    let clean_loop = loop_dir.join("scripts/wrap_clean.sh");
    fs::copy(&clean_wrapper, &clean_loop).unwrap();
    fs::set_permissions(&clean_loop, fs::Permissions::from_mode(0o755)).unwrap();
    let stubborn_loop = loop_dir.join("scripts/wrap_stubborn.sh");
    fs::copy(&stubborn_wrapper, &stubborn_loop).unwrap();
    fs::set_permissions(&stubborn_loop, fs::Permissions::from_mode(0o755)).unwrap();

    // Clean wrapper exits within grace on mutant timeout (`i -= 1` loops forever).
    let (code_exited, stdout_exited, stderr_exited) = tmt(
        &loop_dir,
        &[
            "--work-dir",
            loop_work.to_str().unwrap(),
            "--isolate-tests",
            "--timeout",
            "1",
            "--test-wrapper",
            "scripts/wrap_clean.sh",
            "--wrapper-grace",
            "2",
            "--format",
            "json",
        ],
    );
    assert!(
        code_exited == 0 || code_exited == 2,
        "unexpected exit {code_exited}\nstderr:\n{stderr_exited}"
    );
    let rep_exited: Value = serde_json::from_str(&stdout_exited).unwrap();
    assert!(
        rep_exited["wrapper_grace_outcomes"]["exited"]
            .as_u64()
            .unwrap()
            >= 1,
        "expected wrapper_grace_outcomes.exited >= 1, got {}",
        rep_exited["wrapper_grace_outcomes"]
    );
    assert_eq!(rep_exited["wrapper_grace_outcomes"]["expired"], 0);

    // Stubborn wrapper ignores SIGTERM -> grace expires.
    let (code_expired, stdout_expired, stderr_expired) = tmt(
        &loop_dir,
        &[
            "--work-dir",
            loop_work.to_str().unwrap(),
            "--isolate-tests",
            "--timeout",
            "1",
            "--test-wrapper",
            "scripts/wrap_stubborn.sh",
            "--wrapper-grace",
            "1",
            "--format",
            "json",
        ],
    );
    assert!(
        code_expired == 0 || code_expired == 2,
        "unexpected exit {code_expired}\nstderr:\n{stderr_expired}"
    );
    let rep_expired: Value = serde_json::from_str(&stdout_expired).unwrap();
    assert!(
        rep_expired["wrapper_grace_outcomes"]["expired"]
            .as_u64()
            .unwrap()
            >= 1,
        "expected wrapper_grace_outcomes.expired >= 1, got {}",
        rep_expired["wrapper_grace_outcomes"]
    );
}

#[test]
fn workspace_json_includes_baseline_failure_diagnostics() {
    let dir = temp_dir("workspace-baseline-fail");
    let work = dir.join("work");
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"good\", \"bad\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::create_dir_all(dir.join("good/src")).unwrap();
    fs::write(
        dir.join("good/Cargo.toml"),
        "[package]\nname = \"good\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("good/src/lib.rs"),
        "pub fn f(x: i32) -> i32 { x + 1 }\n#[test] fn ok() { assert_eq!(f(1), 2); }\n",
    )
    .unwrap();

    fs::create_dir_all(dir.join("bad/src")).unwrap();
    fs::write(
        dir.join("bad/Cargo.toml"),
        "[package]\nname = \"bad\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("bad/src/lib.rs"),
        "pub fn g(x: i32) -> i32 { x + 1 }\n#[test] fn fail() { assert_eq!(g(1), 99); }\n",
    )
    .unwrap();

    let (code, stdout, stderr) = tmt(
        &dir,
        &[
            "--work-dir",
            work.to_str().unwrap(),
            "--workspace",
            "--format",
            "json",
        ],
    );
    assert_eq!(code, 1, "stderr:\n{stderr}");
    let json: Value = serde_json::from_str(&stdout).unwrap();
    let errors = json["errors"].as_array().expect("errors array");
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["package"], "bad");
    assert_eq!(errors[0]["evaluation"], "baseline_failed");
    assert!(errors[0]["baseline_failure"].is_object());
}
